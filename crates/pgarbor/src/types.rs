//! Public value types of the embedded API (CLI-08, ARCHITECTURE §11). Fully implemented, frozen (v1).
//! Everything the wire layer (`pgarbor-wire`, which sees only `pgarbor-common`, `pgarbor-types` and
//! this crate) needs is defined or re-exported here.
use std::sync::Arc;

pub use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
pub use pgarbor_storage::{EncryptionKey, MemVfs, SyncMode, VerifyLevel, Vfs};
#[cfg(not(target_arch = "wasm32"))]
pub use pgarbor_storage::OsVfs;
pub use pgarbor_types::{Datum, TypeId};

/// Transaction status byte of ReadyForQuery.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnStatus {
    /// `I`: not in a transaction block.
    Idle,
    /// `T`: in a transaction block.
    InTransaction,
    /// `E`: in a failed transaction block (only ROLLBACK/COMMIT/ROLLBACK TO accepted).
    Failed,
}

impl TxnStatus {
    pub fn byte(self) -> u8 {
        match self {
            TxnStatus::Idle => b'I',
            TxnStatus::InTransaction => b'T',
            TxnStatus::Failed => b'E',
        }
    }
}

/// Wire format code of a parameter or result column.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatCode {
    Text,
    Binary,
}

impl FormatCode {
    /// Parse a wire format code (0 text, 1 binary); anything else is 08P01 `unsupported format code: N`.
    pub fn from_i16(code: i16) -> Result<FormatCode> {
        match code {
            0 => Ok(FormatCode::Text),
            1 => Ok(FormatCode::Binary),
            n => Err(PgError::new(SqlState::PROTOCOL_VIOLATION, format!("unsupported format code: {n}"))),
        }
    }
    pub fn as_i16(self) -> i16 {
        match self {
            FormatCode::Text => 0,
            FormatCode::Binary => 1,
        }
    }
}

/// One result column as sent in RowDescription (the format code is chosen at Bind time).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    pub type_oid: Oid,
    /// `atttypmod`, -1 when none.
    pub type_mod: i32,
    /// `pg_type.typlen` (-1 varlena, -2 cstring) - RowDescription "data type size".
    pub type_len: i16,
    /// OID of the source table or 0.
    pub table_oid: Oid,
    /// Attribute number in `table_oid` or 0.
    pub column_attnum: i16,
    /// The typmod naming the field types of an anonymous `record` (or `record[]`) column, else -1.
    /// It is internal: RowDescription reports `type_mod`, values are printed with this.
    pub record_shape: i32,
}

impl ColumnInfo {
    /// The type to print and send the column's values as.
    pub fn value_type(&self) -> pgarbor_types::TypeId {
        let typmod = if self.record_shape >= 0 { self.record_shape } else { self.type_mod };
        pgarbor_types::TypeId { oid: self.type_oid, typmod }
    }
}

/// Result of one statement.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum StatementResult {
    /// Empty query string / `;`: EmptyQueryResponse.
    Empty,
    /// CommandComplete only (`CREATE TABLE`, `INSERT 0 3`, `BEGIN`, ...).
    Command { tag: String },
    /// RowDescription + DataRows + CommandComplete (`SELECT 5`, `SHOW`, RETURNING, `EXPLAIN`).
    Rows { columns: Vec<ColumnInfo>, rows: Vec<Vec<Datum>>, tag: String },
}

impl StatementResult {
    /// Command tag (`""` for `Empty`).
    pub fn tag(&self) -> &str {
        match self {
            StatementResult::Empty => "",
            StatementResult::Command { tag } | StatementResult::Rows { tag, .. } => tag,
        }
    }
    /// Rows of a `Rows` result (empty slice otherwise).
    pub fn rows(&self) -> &[Vec<Datum>] {
        match self {
            StatementResult::Rows { rows, .. } => rows,
            _ => &[],
        }
    }
}

/// One statement's result plus the side messages that go with it, in wire order: NoticeResponses
/// (raised before the statement's rows/CommandComplete), then the result, then ParameterStatus
/// changes.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct StatementOutput {
    /// Result sets that come before `result`, for a statement to which rules added several SELECTs.
    /// Their tag is empty: only the last result set of a statement has one.
    pub earlier: Vec<StatementResult>,
    pub result: StatementResult,
    pub notices: Vec<PgError>,
    /// `(name, value)` of GUC_REPORT parameters that changed during the statement.
    pub param_status: Vec<(String, String)>,
    /// Per-column formats of `Rows` results (the Bind rules: empty = all text, one = all columns,
    /// else one per column). Only a FETCH from a BINARY SQL cursor sets it, to binary, because PG
    /// sets the cursor portal's result format at DECLARE.
    pub result_formats: Vec<FormatCode>,
}

/// Outcome of a simple Query message: the results of the statements that completed, then optionally
/// the error that stopped the rest.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SimpleQueryOutput {
    pub statements: Vec<StatementOutput>,
    /// The failing statement's error, if any (remaining statements were NOT run).
    pub error: Option<PgError>,
    /// Notices raised by the failing statement before it failed (sent before the ErrorResponse).
    pub error_notices: Vec<PgError>,
    /// ParameterStatus changes caused by the rollback after an error.
    pub error_param_status: Vec<(String, String)>,
    /// Status byte for ReadyForQuery.
    pub status: TxnStatus,
}

impl SimpleQueryOutput {
    /// `Ok(statement outputs)` or the error.
    pub fn into_result(self) -> Result<Vec<StatementOutput>> {
        match self.error {
            Some(e) => Err(e),
            None => Ok(self.statements),
        }
    }
}

/// Describe(Statement) answer.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct StatementDescription {
    /// ParameterDescription type OIDs.
    pub param_oids: Vec<Oid>,
    /// RowDescription columns, `None` = NoData.
    pub columns: Option<Vec<ColumnInfo>>,
}

/// One DataRow: per column the encoded bytes (`None` = NULL) in the portal's result format.
pub type EncodedRow = Vec<Option<Vec<u8>>>;

/// How an Execute ended.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortalStatus {
    /// Row limit reached: PortalSuspended.
    Suspended,
    /// CommandComplete with this tag.
    Complete { tag: String },
    /// EmptyQueryResponse.
    Empty,
}

/// Result of one Execute message.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct PortalOutput {
    pub rows: Vec<EncodedRow>,
    pub status: PortalStatus,
    pub notices: Vec<PgError>,
    pub param_status: Vec<(String, String)>,
}

/// An asynchronous notification (LISTEN/NOTIFY) ready for delivery to this session.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub channel: String,
    pub payload: String,
    /// Backend pid of the notifying session.
    pub pid: i32,
}

/// Options for opening/creating a database file.
// CONTRACT
#[derive(Clone, Debug)]
pub struct OpenOptions {
    /// Shared read-only open: every write fails with 25006.
    pub read_only: bool,
    pub sync: SyncMode,
    /// Page cache capacity in pages.
    pub cache_pages: usize,
    pub verify: VerifyLevel,
    /// File system. `None` = the OS. Use `MemVfs` for in-memory databases and WASM (the host supplies
    /// a `Vfs` over its own storage).
    pub vfs: Option<Arc<dyn Vfs>>,
    /// Page size for `create`.
    pub page_size: u32,
    /// Name of the first branch for `create`.
    pub initial_branch: String,
    /// `max_connections`.
    pub max_sessions: usize,
    /// `max_prepared_transactions`; 0, PostgreSQL's default, disables `PREPARE TRANSACTION`. Those prepared
    /// by an earlier run can be committed or rolled back whatever it is.
    pub max_prepared_transactions: usize,
    /// Server settings given at start, as PostgreSQL's `-c name=value`. They outrank what `ALTER SYSTEM`
    /// stored.
    pub settings: Vec<(String, String)>,
    /// Optional 256-bit master key for per-page encryption at rest (`EncryptedVfs`).
    pub encryption_key: Option<pgarbor_storage::EncryptionKey>,
    /// Enable the opt-in sequential `PGAWAL01` micro-WAL sidecar (`<path>.wal`). Default `false`.
    pub micro_wal: bool,
}

impl Default for OpenOptions {
    fn default() -> OpenOptions {
        OpenOptions {
            read_only: false,
            sync: SyncMode::Full,
            cache_pages: 8192,
            verify: VerifyLevel::Roots,
            vfs: None,
            page_size: 8192,
            initial_branch: "main".to_string(),
            max_sessions: 100,
            max_prepared_transactions: 0,
            settings: Vec::new(),
            encryption_key: None,
            micro_wal: false,
        }
    }
}

impl OpenOptions {
    /// Options for a throw-away in-memory database: a fresh `MemVfs`, `SyncMode::Off`.
    pub fn in_memory() -> OpenOptions {
        OpenOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..OpenOptions::default() }
    }

    /// Validate `wal_sync_method` (if configured in `self.settings`) and return the effective method.
    pub fn validated_wal_sync_method(&self) -> pgarbor_common::Result<pgarbor_storage::WalSyncMethod> {
        if let Some((_, value)) = self.settings.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("wal_sync_method")) {
            Ok(pgarbor_core::durability::validate_wal_sync_method(value)?.method)
        } else {
            Ok(pgarbor_storage::WalSyncMethod::default())
        }
    }

    /// Validating variant of [`OpenOptions::to_engine_options`]: rejects invalid `wal_sync_method`
    /// values instead of silently falling back to the default.
    pub fn try_to_engine_options(&self) -> pgarbor_common::Result<pgarbor_core::EngineOptions> {
        let wal_sync_method = self.validated_wal_sync_method()?;
        let mut opts = self.to_engine_options();
        opts.wal_sync_method = wal_sync_method;
        Ok(opts)
    }

    /// The core engine options these map to.
    pub fn to_engine_options(&self) -> pgarbor_core::EngineOptions {
        let mut sync = self.sync;
        if let Some((_, value)) = self.settings.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("fsync")) {
            let norm = value.trim().to_ascii_lowercase();
            match norm.as_str() {
                "off" | "false" | "0" | "no" | "f" | "n" => sync = SyncMode::Off,
                "on" | "true" | "1" | "yes" | "t" | "y" if self.vfs.is_none() => sync = self.sync,
                _ => {}
            }
        }
        let vfs: Option<Arc<dyn Vfs>> = if let Some(key) = &self.encryption_key {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let base: Arc<dyn Vfs> = self
                    .vfs
                    .clone()
                    .unwrap_or_else(|| Arc::new(pgarbor_storage::OsVfs));
                Some(Arc::new(pgarbor_storage::EncryptedVfs::new(base, key.clone())))
            }
            #[cfg(target_arch = "wasm32")]
            {
                self.vfs
                    .clone()
                    .map(|base| Arc::new(pgarbor_storage::EncryptedVfs::new(base, key.clone())) as Arc<dyn Vfs>)
            }
        } else {
            self.vfs.clone()
        };
        let mut wal_sync_method = pgarbor_storage::WalSyncMethod::default();
        if let Some((_, value)) = self.settings.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("wal_sync_method"))
            && let Ok(decision) = pgarbor_core::durability::validate_wal_sync_method(value)
        {
            wal_sync_method = decision.method;
        }
        let micro_wal = self.micro_wal || std::env::var("PGARBOR_MICRO_WAL").ok().is_some_and(|v| {
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        });
        pgarbor_core::EngineOptions {
            vfs,
            sync,
            cache_pages: self.cache_pages,
            read_only: self.read_only,
            verify: self.verify,
            page_size: self.page_size,
            db_uuid: None,
            initial_branch: self.initial_branch.clone(),
            max_sessions: self.max_sessions,
            micro_wal,
            wal_sync_method,
            wal_ring_bytes: 64 << 20,
        }
    }
}

/// Who connects and how (embedded `Database::session` and the wire server's startup packet).
// CONTRACT
#[derive(Clone, Debug)]
pub struct SessionOptions {
    /// Role name; must exist and have LOGIN (28000 `role "x" does not exist` otherwise).
    pub user: String,
    /// Logical database name; unknown names are 3D000 `database "x" does not exist`.
    pub database: String,
    pub application_name: String,
    pub client_addr: Option<String>,
    pub client_port: Option<i32>,
    /// The address this session was reached on (None = embedded or Unix socket).
    pub server_addr: Option<String>,
    pub server_port: Option<i32>,
    /// Length of the cancel secret in BackendKeyData (4 for protocol 3.0, 32 for 3.2).
    pub cancel_key_len: usize,
    /// Startup GUCs from the `options` parameter (`-c name=value`) and unrecognized startup
    /// parameters that are valid GUC names, applied in order with session scope.
    pub startup_gucs: Vec<(String, String)>,
    /// Server-start `-c name=value` settings (PG source `command line`), applied before
    /// `startup_gucs` so that `RESET` returns to them.
    pub command_line_gucs: Vec<(String, String)>,
    /// The caller converts what it gets from its client with [`crate::Session::text_codec`], and
    /// `client_encoding` starts as the database's encoding. Otherwise the session takes SQL text and names
    /// as Unicode.
    pub converts_text: bool,
}

impl Default for SessionOptions {
    fn default() -> SessionOptions {
        SessionOptions {
            user: "postgres".to_string(),
            database: "postgres".to_string(),
            application_name: String::new(),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            cancel_key_len: 4,
            startup_gucs: Vec::new(),
            command_line_gucs: Vec::new(),
            converts_text: false,
        }
    }
}

/// What the wire layer needs to authenticate a role (SCRAM/MD5/cleartext).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleAuth {
    pub name: String,
    pub oid: Oid,
    pub can_login: bool,
    pub superuser: bool,
    /// Stored verifier (`SCRAM-SHA-256$4096:salt$stored:server` or `md5...`); None = no password.
    pub password_verifier: Option<String>,
    /// `rolvaliduntil` as timestamptz microseconds since 2000-01-01.
    pub valid_until: Option<i64>,
    pub conn_limit: i32,
}

/// What [`crate::Database::diff_branch`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchDiff {
    pub branch: String,
    /// Commit of the base state.
    pub base_seq: u64,
    pub head_seq: u64,
    /// Changes turning the base schema into the head schema, in creation order of the object kinds.
    pub schema: Vec<pgarbor_catalog::diff::SchemaChange>,
}

/// Branch summary for listings.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchInfo {
    pub name: String,
    /// Hyphenated UUID.
    pub id: String,
    pub parent: Option<String>,
    pub is_default: bool,
    pub deleted: bool,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub head_seq: u64,
    /// Named snapshot labels.
    pub snapshots: Vec<String>,
}

/// Handle that cancels the running statement of one session from another thread (the wire layer's
/// CancelRequest, `pg_cancel_backend`). Cheap to clone, `Send + Sync`.
#[derive(Clone)]
pub struct CancelToken {
    pub(crate) shared: Arc<pgarbor_core::SessionShared>,
}

impl CancelToken {
    /// Request cancellation of the current statement (57014 `canceling statement due to user request`).
    pub fn cancel(&self) {
        self.shared.interrupts.request_cancel();
    }
    /// Request termination of the session (FATAL 57P01).
    pub fn terminate(&self) {
        self.shared.interrupts.request_terminate();
    }
    /// The session has been asked to terminate.
    pub fn is_terminating(&self) -> bool {
        self.shared.interrupts.is_terminating()
    }
    /// Backend pid.
    pub fn pid(&self) -> i32 {
        self.shared.id.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bytes_and_format_codes() {
        assert_eq!(TxnStatus::Idle.byte(), b'I');
        assert_eq!(TxnStatus::Failed.byte(), b'E');
        assert_eq!(FormatCode::from_i16(1).unwrap(), FormatCode::Binary);
        assert_eq!(FormatCode::from_i16(7).unwrap_err().sqlstate.code(), "08P01");
    }

    #[test]
    fn in_memory_options() {
        let o = OpenOptions::in_memory();
        assert!(o.vfs.is_some());
        assert_eq!(o.sync, SyncMode::Off);
    }

    #[test]
    fn fsync_setting_controls_engine_sync_mode() {
        let mut o = OpenOptions::default();
        assert_eq!(o.to_engine_options().sync, SyncMode::Full);
        o.settings.push(("fsync".into(), "off".into()));
        assert_eq!(o.to_engine_options().sync, SyncMode::Off);
        o.settings.push(("FSYNC".into(), "on".into()));
        assert_eq!(o.to_engine_options().sync, SyncMode::Full);
    }

    #[test]
    fn wal_sync_method_setting_propagates_to_engine_options() {
        let mut o = OpenOptions::default();
        assert_eq!(o.to_engine_options().wal_sync_method, pgarbor_storage::WalSyncMethod::Fdatasync);
        o.settings.push(("wal_sync_method".into(), "fsync_writethrough".into()));
        assert_eq!(
            o.to_engine_options().wal_sync_method,
            pgarbor_storage::WalSyncMethod::FsyncWritethrough
        );
        o.settings.push(("WAL_SYNC_METHOD".into(), "open_datasync".into()));
        assert_eq!(
            o.to_engine_options().wal_sync_method,
            pgarbor_storage::WalSyncMethod::OpenDatasync
        );
        o.settings.push(("wal_sync_method".into(), "bogus_sync".into()));
        assert_eq!(o.try_to_engine_options().unwrap_err().sqlstate.code(), "22023");
    }

    #[test]
    fn encrypted_database_sql_roundtrip_and_compact() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("enc.pga");
        let key = EncryptionKey::from_raw([0xABu8; 32]);
        let secret = "PGARBOR_EMBEDDED_TOP_SECRET_VALUE_778899";

        let opts = OpenOptions {
            sync: SyncMode::Off,
            encryption_key: Some(key.clone()),
            ..OpenOptions::default()
        };
        let db = crate::Database::create(&path, opts).expect("create encrypted");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query(&format!(
            "CREATE TABLE secrets (id int primary key, body text); \
             INSERT INTO secrets VALUES (1, '{secret}');"
        ))
        .expect("insert");
        drop(s);
        db.close().expect("close");
        drop(db);

        let raw = std::fs::read(&path).expect("read raw");
        assert!(
            !raw.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "raw .pga leaked plaintext secret"
        );
        assert!(
            !raw.windows(b"secrets".len()).any(|w| w == b"secrets"),
            "raw .pga leaked table name"
        );

        // Reopen without key fails closed and preserves raw bytes verbatim.
        let err = crate::Database::open(&path, OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() })
            .expect_err("plain open must fail");
        assert_eq!(err.sqlstate.code(), "XX001");
        assert_eq!(std::fs::read(&path).expect("raw after reject"), raw);

        // Reopen with key, read rows, compact, and verify encryption is preserved.
        let reopened = crate::Database::open(
            &path,
            OpenOptions {
                sync: SyncMode::Off,
                encryption_key: Some(key.clone()),
                ..OpenOptions::default()
            },
        )
        .expect("reopen encrypted");
        let mut s2 = reopened.session("main", SessionOptions::default()).expect("session2");
        let out = s2
            .simple_query("SELECT id, body FROM secrets")
            .expect("select");
        let rows = out[0].result.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1], Datum::Text(secret.to_string()));
        drop(s2);

        reopened.compact().expect("compact encrypted");
        reopened.close().expect("close after compact");
        drop(reopened);

        let compacted_raw = std::fs::read(&path).expect("read compacted raw");
        assert!(
            !compacted_raw.windows(secret.len()).any(|w| w == secret.as_bytes()),
            "compacted .pga leaked plaintext secret"
        );
        assert_eq!(
            crate::Database::open(&path, OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() })
                .expect_err("plain open after compact must fail")
                .sqlstate
                .code(),
            "XX001"
        );
        let after_compact = crate::Database::open(
            &path,
            OpenOptions {
                sync: SyncMode::Off,
                encryption_key: Some(key),
                ..OpenOptions::default()
            },
        )
        .expect("reopen after compact");
        let mut s3 = after_compact.session("main", SessionOptions::default()).expect("session3");
        let out3 = s3.simple_query("SELECT body FROM secrets WHERE id = 1").expect("select3");
        assert_eq!(out3[0].result.rows()[0][0], Datum::Text(secret.to_string()));
        drop(s3);
        after_compact.close().expect("final close");
    }
}
