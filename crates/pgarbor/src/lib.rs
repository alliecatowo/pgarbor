//! PGArbor embedded API: [`Database`], [`Session`], statement dispatch, GUCs, prepared statements and
//! portals (ARCHITECTURE §11, seed task CLI-08). The wire server (`pgarbor-wire`) is a thin protocol
//! translator over this crate: it contains no SQL semantics.
//!
//! CONTRACT: everything marked `// CONTRACT` is frozen at `contracts-v1`; see
//! `contracts/crates/pgarbor.md`.
//!
//! ```ignore
//! use pgarbor::{Database, OpenOptions, SessionOptions};
//! let db = Database::open_or_create("dev.pga", OpenOptions::default())?;
//! let mut s = db.session("main", SessionOptions::default())?;
//! let out = s.simple_query("CREATE TABLE t(id int primary key); INSERT INTO t VALUES (1); SELECT * FROM t")?;
//! assert_eq!(out[2].result.rows().len(), 1);
//! s.parse("q1", "SELECT * FROM t WHERE id = $1", &[])?;           // extended protocol primitives
//! db.create_branch("feature", "main")?;                           // O(1) copy-on-write fork
//! ```
//! ## Module map
//! | area | modules |
//! |---|---|
//! | public data | [`types`] |
//! | database + branches | [`database`], [`branches`], [`bootstrap`] |
//! | session | [`session`], [`txn_block`], [`simple_query`], [`run_stmt`], [`ctx_build`], [`extended`], [`prepared`], [`portal`], [`session_utility`], [`engine_info`], [`notify`] |
//! | configuration | [`guc_def`], [`guc_table`] (generated), [`guc_value`], [`guc`], [`guc_derive`] |
//! | bindings seam | [`ffi`] |

pub mod apply;
mod autovacuum;
pub mod bootstrap;
pub mod branches;
pub mod ctx_build;
pub mod database;
pub use database::server_lock_file;
mod rebuild_keys;
pub mod engine_info;
pub mod extended;
mod fastpath;
pub mod ffi;
pub mod guc;
pub use pgarbor_sql::lex;
pub mod guc_def;
pub mod guc_derive;
pub mod guc_system;
pub mod guc_table;
pub mod guc_value;
pub mod notify;
pub mod pg_stat_statements;
pub mod plancache;
pub mod portal;
pub mod prepared;
mod query_id;
pub mod reclaim_worker;
pub mod row_stream;
pub mod run_stmt;
mod server_config;
pub mod session;
mod table_at;
mod session_load;
pub mod session_utility;
pub mod simple_query;
pub(crate) mod log_prefix;
mod stmt_log;
pub mod txn_block;
pub mod types;

pub use database::{Database, EphemeralBranch};
pub use pgarbor_types::text::format::quote_identifier;
pub use pgarbor_exec::copy::{CopyChannel, MemChannel};
pub use pgarbor_sql::ir::CopyDirection;
pub use guc::{GucScope, GucSource, GucTable};
pub use session::{NoticeSink, Session};
pub use pgarbor_branches::{BranchRef, DiffBase};
pub use pgarbor_catalog::diff::{render_diff, ChangeKind, SchemaChange};
pub use pgarbor_catalog::masking::{MaskContext, MaskPolicy, MaskRegistry, MaskRule};
pub use pgarbor_exec::context::MaskConfig;
pub use types::{
    BranchDiff, BranchInfo, CancelToken, ColumnInfo, Datum, EncodedRow, EncryptionKey, FormatCode, Notification, OpenOptions, Oid, PgError, PortalOutput,
    PortalStatus, Result, RoleAuth, SessionOptions, Severity, SimpleQueryOutput, SqlState, StatementDescription,
    StatementOutput, StatementResult, SyncMode, TxnStatus, TypeId, VerifyLevel,
};
