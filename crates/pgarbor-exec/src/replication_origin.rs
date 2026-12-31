//! Replication origins (PostgreSQL `replication/logical/origin.c`). An origin is a shared catalog row; how
//! far it has come is stored apart and outside transactions, as PostgreSQL's progress is.
use crate::concurrent_index::change_catalog;
use crate::Executor;
use pgarbor_catalog::model::{CatalogObject, ObjKind, ReplicationOrigin};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

/// What the server keeps about origins beyond the catalog.
pub trait ReplicationOrigins {
    /// `(roident, remote_lsn, local_lsn)` of the origins that have progress.
    fn all(&self) -> Result<Vec<(Oid, u64, u64)>>;
    /// Set the progress of `origin`, `None` to forget it. Durable at once.
    fn set_progress(&self, origin: Oid, progress: Option<(u64, u64)>) -> Result<()>;
    /// The origin this session replays.
    fn session(&self) -> Option<Oid>;
    fn set_session(&self, origin: Option<Oid>);
    /// The backend that has `origin` set up.
    fn holder(&self, origin: Oid) -> Option<i32>;
    /// The remote position this transaction's commit brings the session's origin to.
    fn set_commit_position(&self, remote: Option<u64>);
    /// Effective `max_active_replication_origins` limit.
    fn max_active(&self) -> usize {
        10
    }
    /// Number of distinct replication origins currently active in sessions.
    fn active_count(&self) -> usize {
        0
    }
    /// Atomically validate session/holder/`max_active_replication_origins` limits and bind
    /// `origin` to this session.
    fn try_setup_session(&self, origin: Oid) -> Result<()> {
        let max_active = self.max_active();
        if max_active == 0 {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cannot query or manipulate replication origin when max_active_replication_origins is 0",
            ));
        }
        if self.session().is_some() {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cannot setup replication origin when one is already setup",
            ));
        }
        if let Some(pid) = self.holder(origin) {
            return Err(PgError::new(
                SqlState::OBJECT_IN_USE,
                format!("replication origin with ID {origin} is already active for PID {pid}"),
            ));
        }
        if self.active_count() >= max_active {
            return Err(PgError::new(
                SqlState(*b"53400"),
                format!("could not find free replication state slot for replication origin with ID {origin}"),
            )
            .with_hint("Increase \"max_active_replication_origins\" and try again."));
        }
        self.set_session(Some(origin));
        Ok(())
    }
}

const LAST_ID: Oid = 0xfffe;

fn find(ex: &Executor, name: &str) -> Option<Oid> {
    ex.se().env.snapshot().data().replication_origins.values().find(|o| o.name == name).map(|o| o.oid)
}

fn existing(ex: &Executor, name: &str) -> Result<Oid> {
    find(ex, name).ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_OBJECT, format!("replication origin \"{name}\" does not exist"))
    })
}

fn not_set_up() -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "no replication origin is configured")
}

fn name_of(args: &[Datum]) -> Result<&str> {
    args.first().and_then(Datum::as_str).ok_or_else(|| PgError::internal("replication origin functions take a name"))
}

fn lsn_of(args: &[Datum], at: usize) -> Result<u64> {
    match args.get(at) {
        Some(Datum::Int8(v)) => Ok(*v as u64),
        _ => Err(PgError::internal("replication origin functions take a pg_lsn")),
    }
}

/// InvalidXLogRecPtr is NULL.
fn lsn(v: u64) -> Datum {
    if v == 0 {
        Datum::Null
    } else {
        Datum::Int8(v as i64)
    }
}

pub(crate) fn call(ex: &mut Executor, proc: &str, args: &[Datum]) -> Result<Datum> {
    let services = ex.cx.se.services;
    let origins = services
        .replication_origins()
        .ok_or_else(|| PgError::unimplemented("TYP-42", format!("function {proc} without a server")))?;
    let progress_of = |id: Oid| -> Result<Datum> {
        Ok(origins.all()?.iter().find(|p| p.0 == id).map_or(Datum::Null, |p| lsn(p.1)))
    };
    match proc {
        "pg_replication_origin_create" => {
            let name = name_of(args)?;
            if name.starts_with("pg_") || name.eq_ignore_ascii_case("none") || name.eq_ignore_ascii_case("any") {
                return Err(PgError::new(SqlState::RESERVED_NAME, format!("replication origin name \"{name}\" is reserved"))
                    .with_detail("Origin names \"any\", \"none\", and names starting with \"pg_\" are reserved."));
            }
            if name.len() > 512 {
                return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "replication origin name is too long")
                    .with_detail("Replication origin names must be no longer than 512 bytes."));
            }
            if find(ex, name).is_some() {
                return Err(PgError::new(
                    SqlState::UNIQUE_VIOLATION,
                    "duplicate key value violates unique constraint \"pg_replication_origin_roname_index\"",
                )
                .with_detail(format!("Key (roname)=({name}) already exists.")));
            }
            let taken = &ex.se().env.snapshot().data().replication_origins;
            let id = (1..=LAST_ID).find(|id| !taken.contains_key(id)).ok_or_else(|| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "could not find free replication origin ID")
            })?;
            let row = ReplicationOrigin { oid: id, name: name.to_string() };
            change_catalog(ex.cx, |ddl| ddl.put(CatalogObject::ReplicationOrigin(row)))?;
            // A dropped origin of the same ID leaves nothing to the new one.
            origins.set_progress(id, None)?;
            Ok(Datum::Oid(id))
        }
        "pg_replication_origin_drop" => {
            let id = existing(ex, name_of(args)?)?;
            if let Some(pid) = origins.holder(id) {
                return Err(PgError::new(
                    SqlState::OBJECT_IN_USE,
                    format!("could not drop replication origin with ID {id}, in use by PID {pid}"),
                ));
            }
            change_catalog(ex.cx, |ddl| ddl.remove(ObjKind::ReplicationOrigin, id))?;
            Ok(Datum::Null)
        }
        "pg_replication_origin_oid" => Ok(find(ex, name_of(args)?).map_or(Datum::Null, Datum::Oid)),
        "pg_replication_origin_session_setup" => {
            if origins.max_active() == 0 {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "cannot query or manipulate replication origin when max_active_replication_origins is 0",
                ));
            }
            let id = existing(ex, name_of(args)?)?;
            origins.try_setup_session(id)?;
            Ok(Datum::Null)
        }
        "pg_replication_origin_session_reset" => {
            origins.session().ok_or_else(not_set_up)?;
            origins.set_session(None);
            Ok(Datum::Null)
        }
        "pg_replication_origin_session_is_setup" => Ok(Datum::Bool(origins.session().is_some())),
        "pg_replication_origin_session_progress" => progress_of(origins.session().ok_or_else(not_set_up)?),
        "pg_replication_origin_xact_setup" => {
            origins.session().ok_or_else(not_set_up)?;
            origins.set_commit_position(Some(lsn_of(args, 0)?));
            Ok(Datum::Null)
        }
        "pg_replication_origin_xact_reset" => {
            origins.set_commit_position(None);
            Ok(Datum::Null)
        }
        "pg_replication_origin_advance" => {
            let id = existing(ex, name_of(args)?)?;
            if let Some(pid) = origins.holder(id).filter(|pid| *pid != services.backend_pid()) {
                return Err(PgError::new(
                    SqlState::OBJECT_IN_USE,
                    format!("replication origin with ID {id} is already active for PID {pid}"),
                ));
            }
            // No local commit goes with a position set by hand.
            origins.set_progress(id, Some((lsn_of(args, 1)?, 0)))?;
            Ok(Datum::Null)
        }
        "pg_replication_origin_progress" => progress_of(existing(ex, name_of(args)?)?),
        other => Err(PgError::internal(format!("function {other} is not a replication origin function"))),
    }
}
