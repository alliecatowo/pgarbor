//! Engine and session options. CONTRACT. Data only, fully implemented.
use pgarbor_branches::BranchRef;
use pgarbor_common::{DatabaseUuid, Oid};
use pgarbor_storage::{SyncMode, VerifyLevel, Vfs};
use std::sync::Arc;

// CONTRACT
#[derive(Clone, Debug)]
pub struct EngineOptions {
    /// File system; `None` = the real OS file system (`OsVfs`). Tests pass `MemVfs`/`FaultVfs`.
    pub vfs: Option<Arc<dyn Vfs>>,
    pub sync: SyncMode,
    /// Page cache capacity in pages (default 8192).
    pub cache_pages: usize,
    /// Open read-only (shared lock; every write → 25006 `cannot execute <cmd> in a read-only
    /// transaction`, all branch admin → 25006 storage `read_only`).
    pub read_only: bool,
    /// Verification at open (default `Roots`).
    pub verify: VerifyLevel,
    /// Page size for `create` (default 8192).
    pub page_size: u32,
    /// Fixed database UUID for `create` (tests); `None` = random.
    pub db_uuid: Option<DatabaseUuid>,
    /// Name of the first branch on `create` (default "main").
    pub initial_branch: String,
    /// Maximum concurrent sessions (PG `max_connections`, default 100). Exceeding →
    /// 53300 `sorry, too many clients already` (FATAL).
    pub max_sessions: usize,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions {
            vfs: None,
            sync: SyncMode::Full,
            cache_pages: 8192,
            read_only: false,
            verify: VerifyLevel::Roots,
            page_size: 8192,
            db_uuid: None,
            initial_branch: "main".to_string(),
            max_sessions: 100,
        }
    }
}

// CONTRACT
/// What a client session binds to at startup (RFC 001 §8: a connection binds to ONE branch for its
/// lifetime). `database_oid` comes from the catalog (pgarbor crate resolves the startup `database`
/// TLS metadata attached to an active backend session (`pg_stat_ssl`).
#[derive(Clone, Debug, PartialEq, Eq, Default, serde::Serialize)]
pub struct SslSessionInfo {
    pub version: String,
    pub cipher: String,
    pub bits: i32,
    pub client_dn: Option<String>,
    pub client_serial: Option<String>,
    pub issuer_dn: Option<String>,
}

/// name); v1 supports only `pgarbor_branches::POSTGRES_DATABASE_OID` (5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRequest {
    pub branch: BranchRef,
    pub database_oid: Oid,
    pub database_name: String,
    pub user: String,
    /// OID of the role that logged in, which a later `ALTER ROLE ... RENAME` does not change.
    pub authenticated_role: Oid,
    pub application_name: String,
    /// `pg_stat_activity.client_addr` (None = local/embedded).
    pub client_addr: Option<String>,
    pub client_port: Option<i32>,
    /// The address this session was reached on (None = embedded or Unix socket).
    pub server_addr: Option<String>,
    pub server_port: Option<i32>,
    /// Cancel secret length: 4 for protocol 3.0, up to 256 bytes for 3.2 (PG18 uses 32).
    pub cancel_key_len: usize,
    /// A session serving another session's statement, not a client connection: visible like any
    /// backend, but outside the role and database connection limits.
    pub internal: bool,
    /// An autovacuum worker: it takes no session slot, gives way to whoever waits for its locks, and is
    /// stopped by whatever needs its database or branch to itself.
    pub autovacuum: bool,
    /// Negotiated TLS details for this session (`None` when plaintext/Unix/embedded).
    pub ssl: Option<SslSessionInfo>,
}

impl SessionRequest {
    /// Embedded default: branch `branch`, database "postgres" (oid 5), user "postgres".
    pub fn embedded(branch: &str) -> SessionRequest {
        SessionRequest {
            branch: BranchRef::name(branch),
            database_oid: pgarbor_branches::POSTGRES_DATABASE_OID,
            database_name: "postgres".to_string(),
            user: "postgres".to_string(),
            authenticated_role: 10,
            application_name: String::new(),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            cancel_key_len: 4,
            internal: false,
            autovacuum: false,
            ssl: None,
        }
    }
}
