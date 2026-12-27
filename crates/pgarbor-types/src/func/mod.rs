//! Builtin function registry and dispatch (TYPE-12).
//!
//! Every builtin `pg_proc` row (generated `catalog_data::PROCS`) carries the `ImplModule` that
//! implements it. `implementation(proc_oid)` asks that module's `lookup(proc)` for a function
//! pointer once (at bind/plan time); executors keep the returned `FuncHandle` and call it per row.
//!
//! ```ignore
//! let h = func::implementation(177)?;            // int4pl, i.e. `int4 + int4`
//! let v = h.call(&[Datum::Int4(1), Datum::Int4(2)], &ctx)?;   // Datum::Int4(3)
//! ```
//!
//! Rules enforced HERE (implementations must not re-implement them):
//! - Strict procs (`proisstrict`): any `Datum::Null` argument → result `Datum::Null` (scalar) or an
//!   empty set (SRF) WITHOUT calling the implementation.
//! - Calling a scalar handle on a set-returning proc (or vice versa), an aggregate or a window
//!   function is an internal error (XX000): the binder must route those elsewhere.
//! - A proc whose module has no implementation yet → `0A000` via `<module>::unsupported(proc)`
//!   (never 42883: the function exists in PostgreSQL).
//!
//! Module contract (every module listed in `ImplModule`):
//! ```ignore
//! pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl>;   // match on proc.prosrc (lang 12)
//!                                                                 // or proc.oid (SQL-language builtins)
//! pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError;       // PgError::unimplemented(<lease>, ..)
//! ```
//! Implementations receive exactly `proc.nargs` arguments in declared order, already coerced to the
//! declared argument types (after polymorphic resolution: see `FuncCtx::arg_types`), with
//! defaults filled in and VARIADIC arguments collected into one array argument (except
//! `VARIADIC "any"` procs such as `concat`, `format`, `json_build_object`, which receive the
//! individual values and read their types from `FuncCtx::arg_types`).
//!
//! CONTRACT: all public items are frozen (v1).
use crate::agg;
use crate::array;
use crate::bytea;
use crate::catalog_data::{self, BuiltinProc, ImplModule, ProcKind};
use crate::context::FuncCtx;
use crate::crypto;
use crate::datetime;
use crate::datum::Datum;
use crate::enum_type;
use crate::extra_types;
use crate::formatting;
use crate::json;
use crate::numeric;
use crate::record;
use crate::scalar;
use crate::system_funcs;
use crate::text;
use crate::typmod;
use crate::uuid;
use pgarbor_common::{Oid, PgError, Result, SqlState};

mod helpers;
mod io_procs;
mod support;
pub mod series;

/// Scalar implementation: `args.len() == proc.nargs` (after default/variadic processing).
pub type ScalarFn = fn(&[Datum], &FuncCtx) -> Result<Datum>;
/// Rows of a set-returning function. Scalar SRFs (`generate_series`, `unnest`) yield plain values;
/// SRFs with OUT parameters (`jsonb_each` → (key text, value jsonb)) yield `Datum::Record`.
pub type SetIter = Box<dyn Iterator<Item = Result<Datum>>>;
/// Set-returning implementation. The iterator must own everything it needs ('static).
pub type SetFn = fn(&[Datum], &FuncCtx) -> Result<SetIter>;

/// How a builtin proc is evaluated.
// CONTRACT
#[derive(Clone, Copy)]
pub enum FuncImpl {
    Scalar(ScalarFn),
    Set(SetFn),
    /// prokind 'a': evaluate with `crate::agg::make_aggregate`.
    Aggregate,
    /// prokind 'w': evaluated by pgarbor-exec's window operator.
    Window,
    /// `ImplModule::External`: evaluate with `SessionContext::call_external(_set)`.
    External,
}

impl std::fmt::Debug for FuncImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FuncImpl::Scalar(_) => "Scalar",
            FuncImpl::Set(_) => "Set",
            FuncImpl::Aggregate => "Aggregate",
            FuncImpl::Window => "Window",
            FuncImpl::External => "External",
        })
    }
}

/// A resolved, callable builtin proc.
// CONTRACT
#[derive(Clone, Copy, Debug)]
pub struct FuncHandle {
    pub proc: &'static BuiltinProc,
    pub imp: FuncImpl,
}

impl FuncHandle {
    /// Call a scalar (non-set) function. Applies strictness.
    pub fn call(&self, args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
        if self.proc.strict && args.iter().any(|a| a.is_null()) {
            return Ok(Datum::Null);
        }
        match self.imp {
            FuncImpl::Scalar(f) => {
                let result = f(args, ctx)?;
                if matches!(result, Datum::Text(_) | Datum::Json(_) | Datum::Jsonb(_)) {
                    text::encoding::check_result(ctx.env, &result)?;
                }
                Ok(result)
            }
            FuncImpl::External if !self.proc.retset => ctx.session.call_external(self.proc, args),
            other => Err(PgError::internal(format!(
                "function {} ({:?}) cannot be called as a scalar function",
                self.proc.name, other
            ))),
        }
    }
    /// Call a set-returning function. Applies strictness (NULL argument → empty set).
    pub fn call_set(&self, args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
        if self.proc.strict && args.iter().any(|a| a.is_null()) {
            return Ok(Box::new(std::iter::empty()));
        }
        match self.imp {
            FuncImpl::Set(f) => f(args, ctx),
            FuncImpl::External if self.proc.retset => ctx.session.call_external_set(self.proc, args),
            other => Err(PgError::internal(format!(
                "function {} ({:?}) cannot be called as a set-returning function",
                self.proc.name, other
            ))),
        }
    }
    pub fn is_set_returning(&self) -> bool {
        self.proc.retset
    }
}

/// Resolve the implementation of builtin proc `proc_oid`.
///
/// Errors: unknown OID → 42883 `function with OID N does not exist`; known but not implemented →
/// 0A000 from the owning module.
pub fn implementation(proc_oid: Oid) -> Result<FuncHandle> {
    let proc = catalog_data::builtin_proc(proc_oid).ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function with OID {proc_oid} does not exist"))
    })?;
    implementation_for(proc)
}

/// Same as `implementation` for an already-fetched row.
pub fn implementation_for(proc: &'static BuiltinProc) -> Result<FuncHandle> {
    let imp = match proc.kind {
        ProcKind::Aggregate => Some(FuncImpl::Aggregate),
        ProcKind::Window => Some(FuncImpl::Window),
        _ => match proc.module {
            ImplModule::External => Some(FuncImpl::External),
            _ => module_lookup(proc),
        },
    };
    match imp {
        Some(imp) => Ok(FuncHandle { proc, imp }),
        None => Err(module_unsupported(proc)),
    }
}

/// Convenience: resolve + call a scalar builtin (prefer caching the `FuncHandle`).
pub fn call(proc_oid: Oid, args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    implementation(proc_oid)?.call(args, ctx)
}

/// Convenience: resolve + call a set-returning builtin.
pub fn call_set(proc_oid: Oid, args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    implementation(proc_oid)?.call_set(args, ctx)
}

/// Recovery status and control; the catalog answers them as a primary does.
const RECOVERY_PROCS: &[&str] = &[
    "pg_last_wal_receive_lsn",
    "pg_last_wal_replay_lsn",
    "pg_last_xact_replay_timestamp",
    "pg_wal_replay_pause",
    "pg_wal_replay_resume",
    "pg_is_wal_replay_paused",
    "pg_get_wal_replay_pause_state",
    "pg_promote",
];

/// The positions of the write-ahead log, which the executor reads from the transaction's database file.
pub const WAL_POSITION_PROCS: &[&str] =
    &["pg_current_wal_lsn", "pg_current_wal_insert_lsn", "pg_current_wal_flush_lsn"];

/// What the database file says about itself (`utils/misc/pg_controldata.c`).
pub const CONTROL_DATA_PROCS: &[&str] =
    &["pg_control_system", "pg_control_checkpoint", "pg_control_recovery", "pg_control_init"];

/// Replication origins (`replication/logical/origin.c`); the executor implements them.
pub const REPLICATION_ORIGIN_PROCS: &[&str] = &[
    "pg_replication_origin_create",
    "pg_replication_origin_drop",
    "pg_replication_origin_oid",
    "pg_replication_origin_session_setup",
    "pg_replication_origin_session_reset",
    "pg_replication_origin_session_is_setup",
    "pg_replication_origin_session_progress",
    "pg_replication_origin_xact_setup",
    "pg_replication_origin_xact_reset",
    "pg_replication_origin_advance",
    "pg_replication_origin_progress",
];

/// The functions over the server's data and log directories; `pgarbor_catalog::sysfuncs::server_files`
/// implements them.
pub const SERVER_FILE_PROCS: &[&str] = &[
    "pg_read_file",
    "pg_read_binary_file",
    "pg_stat_file",
    "pg_ls_dir",
    "pg_ls_logdir",
    "pg_ls_waldir",
    "pg_ls_tmpdir",
    "pg_ls_archive_statusdir",
    "pg_ls_summariesdir",
    "pg_ls_logicalsnapdir",
    "pg_ls_logicalmapdir",
    "pg_ls_replslotdir",
    "pg_current_logfile",
];

/// Functions over session and transaction state, ACL columns and sizes, matched by `prosrc` (`age` also
/// names the datetime functions).
/// The builtin language validators (PG `fmgr_internal_validator`, `fmgr_c_validator`,
/// `fmgr_sql_validator`, `plpgsql_validator`). The executor checks the function and its language.
pub const VALIDATOR_PROCS: &[&str] = &["fmgr_internal_validator", "fmgr_c_validator", "fmgr_sql_validator", "plpgsql_validator"];

pub const SESSION_STATE_SRCS: &[&str] = &[
    "inet_client_addr",
    "inet_client_port",
    "inet_server_addr",
    "inet_server_port",
    "xid_age",
    "mxid_age",
    "pg_current_snapshot",
    "pg_get_acl",
    "pg_tablespace_size_oid",
    "pg_tablespace_size_name",
    "pg_tablespace_databases",
    "pg_database_collation_actual_version",
];

/// `pg_stat_get_backend_*` on the sessions of the branch, which the catalog layer answers.
const BACKEND_STATUS_PROCS: &[&str] = &[
    "pg_stat_get_backend_idset",
    "pg_stat_get_backend_pid",
    "pg_stat_get_backend_dbid",
    "pg_stat_get_backend_userid",
    "pg_stat_get_backend_activity",
    "pg_stat_get_backend_activity_start",
    "pg_stat_get_backend_xact_start",
    "pg_stat_get_backend_start",
    "pg_stat_get_backend_client_addr",
    "pg_stat_get_backend_client_port",
    "pg_stat_get_backend_wait_event_type",
    "pg_stat_get_backend_wait_event",
];

/// Server signalling functions that `ImplModule` leaves unsupported and the executor implements.
const SIGNAL_PROCS: &[&str] = &["pg_rotate_logfile", "pg_log_backend_memory_contexts"];

/// The statistics import functions write the catalog, so the executor implements them.
const STATS_IMPORT_PROCS: &[&str] =
    &["pg_restore_relation_stats", "pg_restore_attribute_stats", "pg_clear_relation_stats", "pg_clear_attribute_stats"];

/// Large-object functions need the transaction, so the executor implements them. `lo_import` and
/// `lo_export` (server files) are not supported.
/// The SQL/XML mapping functions, which run queries and so belong to the executor.
pub const XML_MAPPING_PROCS: &[&str] = &[
    "table_to_xml",
    "table_to_xmlschema",
    "table_to_xml_and_xmlschema",
    "query_to_xml",
    "query_to_xmlschema",
    "query_to_xml_and_xmlschema",
    "cursor_to_xml",
    "cursor_to_xmlschema",
    "schema_to_xml",
    "schema_to_xmlschema",
    "schema_to_xml_and_xmlschema",
    "database_to_xml",
    "database_to_xmlschema",
    "database_to_xml_and_xmlschema",
];

const LARGE_OBJECT_PROCS: &[&str] = &[
    "lo_creat", "lo_create", "lo_open", "lo_close", "loread", "lowrite", "lo_lseek", "lo_lseek64",
    "lo_tell", "lo_tell64", "lo_truncate", "lo_truncate64", "lo_unlink", "lo_from_bytea", "lo_get", "lo_import",
    "lo_export",
    "lo_put",
];

/// Builtin C trigger functions. Called directly (outside a trigger) they raise their own error;
/// the executor runs them as triggers (`exec::triggers`). Routed to the executor like large objects.
pub const TRIGGER_PROCS: &[&str] =
    &["suppress_redundant_updates_trigger", "tsvector_update_trigger", "tsvector_update_trigger_column"];

/// The event trigger listings read the executor's record of the firing command.
pub const EVENT_TRIGGER_LISTING_PROCS: &[&str] = &["pg_event_trigger_dropped_objects", "pg_event_trigger_ddl_commands"];

/// What a `table_rewrite` event trigger function reads about the rewrite.
pub const EVENT_TRIGGER_REWRITE_PROCS: &[&str] =
    &["pg_event_trigger_table_rewrite_oid", "pg_event_trigger_table_rewrite_reason"];

fn module_lookup(p: &BuiltinProc) -> Option<FuncImpl> {
    // An aggregate support function, which its module only knows as part of the aggregate.
    if matches!(p.module, ImplModule::AggBasic | ImplModule::AggStats | ImplModule::AggCollect)
        && let Some(found) = support::lookup(p)
    {
        return Some(found);
    }
    let found = match p.module {
        ImplModule::Bool => scalar::bool::lookup(p),
        ImplModule::IntOps => scalar::int_ops::lookup(p),
        ImplModule::FloatOps => scalar::float_ops::lookup(p),
        ImplModule::Numeric => numeric::funcs::lookup(p),
        ImplModule::OidTypes => scalar::oid_types::lookup(p),
        ImplModule::Text => text::funcs::lookup(p).or_else(|| text::encoding::lookup(p)),
        ImplModule::TextFormat => text::format::lookup(p),
        ImplModule::Like => text::like::lookup(p),
        ImplModule::Regex => text::regex::lookup(p),
        ImplModule::Bytea => bytea::lookup(p),
        ImplModule::Crypto => crypto::lookup(p),
        ImplModule::Uuid => uuid::lookup(p),
        ImplModule::Date => datetime::date::lookup(p),
        ImplModule::Time => datetime::time::lookup(p),
        ImplModule::Timestamp => datetime::timestamp::lookup(p),
        ImplModule::Interval => datetime::interval::lookup(p),
        ImplModule::DatetimeFuncs => datetime::funcs::lookup(p),
        ImplModule::Formatting => formatting::lookup(p),
        ImplModule::JsonOps => json::ops::lookup(p),
        ImplModule::JsonBuild => json::build::lookup(p),
        ImplModule::JsonSrf => json::srf::lookup(p),
        ImplModule::ArrayFuncs => array::funcs::lookup(p),
        ImplModule::Record => record::lookup(p),
        ImplModule::Enum => enum_type::lookup(p),
        ImplModule::System => system_funcs::lookup(p),
        ImplModule::Series => series::lookup(p),
        ImplModule::Typmod => typmod::lookup(p),
        ImplModule::AggBasic
        | ImplModule::AggCollect
        | ImplModule::AggStats
        | ImplModule::AggOrderedSet => Some(FuncImpl::Aggregate),
        ImplModule::Window => Some(FuncImpl::Window),
        ImplModule::External => Some(FuncImpl::External),
        ImplModule::Unsupported => text::encoding::lookup(p)
            .or_else(|| XML_MAPPING_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| RECOVERY_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| WAL_POSITION_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| CONTROL_DATA_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| SERVER_FILE_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| BACKEND_STATUS_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| SIGNAL_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| REPLICATION_ORIGIN_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| STATS_IMPORT_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| LARGE_OBJECT_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| TRIGGER_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| EVENT_TRIGGER_LISTING_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| EVENT_TRIGGER_REWRITE_PROCS.contains(&p.name).then_some(FuncImpl::External))
            .or_else(|| SESSION_STATE_SRCS.contains(&p.prosrc).then_some(FuncImpl::External))
            .or_else(|| VALIDATOR_PROCS.contains(&p.prosrc).then_some(FuncImpl::External))
            .or_else(|| extra_types::lookup(p))
            .or_else(|| io_procs::lookup(p))
            .or_else(|| helpers::lookup(p)),
    };
    found.or_else(|| support::lookup(p))
}

fn module_unsupported(p: &BuiltinProc) -> PgError {
    match p.module {
        ImplModule::Bool => scalar::bool::unsupported(p),
        ImplModule::IntOps => scalar::int_ops::unsupported(p),
        ImplModule::FloatOps => scalar::float_ops::unsupported(p),
        ImplModule::Numeric => numeric::funcs::unsupported(p),
        ImplModule::OidTypes => scalar::oid_types::unsupported(p),
        ImplModule::Text => text::funcs::unsupported(p),
        ImplModule::TextFormat => text::format::unsupported(p),
        ImplModule::Like => text::like::unsupported(p),
        ImplModule::Regex => text::regex::unsupported(p),
        ImplModule::Bytea => bytea::unsupported(p),
        ImplModule::Crypto => crypto::unsupported(p),
        ImplModule::Uuid => uuid::unsupported(p),
        ImplModule::Date => datetime::date::unsupported(p),
        ImplModule::Time => datetime::time::unsupported(p),
        ImplModule::Timestamp => datetime::timestamp::unsupported(p),
        ImplModule::Interval => datetime::interval::unsupported(p),
        ImplModule::DatetimeFuncs => datetime::funcs::unsupported(p),
        ImplModule::Formatting => formatting::unsupported(p),
        ImplModule::JsonOps => json::ops::unsupported(p),
        ImplModule::JsonBuild => json::build::unsupported(p),
        ImplModule::JsonSrf => json::srf::unsupported(p),
        ImplModule::ArrayFuncs => array::funcs::unsupported(p),
        ImplModule::Record => record::unsupported(p),
        ImplModule::Enum => enum_type::unsupported(p),
        ImplModule::System => system_funcs::unsupported(p),
        ImplModule::Series => series::unsupported(p),
        ImplModule::Typmod => typmod::unsupported(p),
        ImplModule::AggBasic
        | ImplModule::AggCollect
        | ImplModule::AggStats
        | ImplModule::AggOrderedSet => agg::unsupported_as_function(p),
        ImplModule::Window | ImplModule::External | ImplModule::Unsupported => extra_types::unsupported(p),
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use crate::catalog_data::procs_named;

    /// `to_ascii` lives with the encodings, not with the other text functions.
    #[test]
    fn to_ascii_has_an_implementation() {
        assert!(procs_named("to_ascii").all(|p| matches!(module_lookup(p), Some(FuncImpl::Scalar(_)))));
    }
}
