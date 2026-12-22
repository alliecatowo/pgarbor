//! `pgarbor_table_at`: read a table through a short read-only session on another branch, so that
//! branch's visibility, row security, privileges and types apply.

use std::sync::Arc;

use pgarbor_catalog::branch_read::{relation_shape, resolve_on_branch, BranchCatalogs};
use pgarbor_catalog::session::{BranchRows, BranchTable};
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{BranchId, Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

use crate::database::Database;
use crate::session::Session;
use crate::types::SessionOptions;

#[derive(Debug)]
struct Catalogs {
    db: Database,
    search_path: SearchPath,
    user: Oid,
    database: Oid,
}

impl BranchCatalogs for Catalogs {
    fn env(&self, branch: &str) -> Result<(BranchId, CatalogEnv)> {
        let (id, snapshot) = crate::bootstrap::read_catalog_in(&self.db, branch, self.database)?;
        let env = CatalogEnv::new(snapshot, &self.search_path, self.user)?;
        Ok((id, env.with_session(self.user, self.database)))
    }
}

/// Rows fetched between checks for a cancel request.
const BATCH: usize = 1000;

pub(crate) fn read(
    db: &Database,
    settings: Vec<(String, String)>,
    current: &str,
    caller: &Arc<pgarbor_core::SessionShared>,
    request: BranchTable,
) -> Result<BranchRows> {
    caller.interrupts.check()?;
    let branch = request.branch;
    // A second session on this branch could wait forever on locks this one holds.
    if branch == current {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("pgarbor_table_at cannot read the current branch \"{branch}\""),
        )
        .with_hint("Query the table directly."));
    }
    // The attachment validates the expected role OID against the catalog used to connect.
    let mut startup_gucs = settings;
    startup_gucs.push(("default_transaction_read_only".to_string(), "on".to_string()));
    startup_gucs.push(("role".to_string(), "none".to_string()));
    let opts = SessionOptions { user: request.session_role_name.to_string(), database: caller.database_name.clone(), startup_gucs, ..SessionOptions::default() };
    let mut reader = crate::bootstrap::connect_internal(db, branch, opts, request.session_role)?;
    reader.handle.shared().interrupts.set_parent(caller);
    // The caller waits for the reader from here on, which a lock cycle may run through.
    let serving = Serving::new(db, reader.handle.shared().id, caller.id);
    declare(&mut reader, request)?;
    Ok(Box::new(Rows { reader: Some(reader), _serving: serving, caller: Arc::clone(caller), batch: Vec::new().into_iter() }))
}

/// Keeps the reader and its caller one process to deadlock detection while this lives.
struct Serving {
    db: Database,
    reader: pgarbor_core::SessionId,
}

impl Serving {
    fn new(db: &Database, reader: pgarbor_core::SessionId, caller: pgarbor_core::SessionId) -> Self {
        db.inner.engine.locks().serve(reader, caller);
        Serving { db: db.clone(), reader }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.db.inner.engine.locks().end_serving(self.reader);
    }
}

/// The rows of an open read. The reader session, with its snapshot and locks, lasts until the last
/// row is fetched or this is dropped.
struct Rows {
    reader: Option<Session>,
    _serving: Serving,
    caller: Arc<pgarbor_core::SessionShared>,
    batch: std::vec::IntoIter<Vec<Datum>>,
}

impl Rows {
    fn refill(&mut self) -> Result<()> {
        let Some(reader) = self.reader.as_mut() else { return Ok(()) };
        self.caller.interrupts.check()?;
        let (rows, done) = reader.portal_rows("", BATCH)?;
        self.batch = rows.into_iter();
        if done {
            self.reader = None;
        }
        Ok(())
    }
}

impl Iterator for Rows {
    type Item = Result<Datum>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.batch.next() {
                return Some(Ok(Datum::Record(row)));
            }
            self.reader.as_ref()?;
            if let Err(error) = self.refill() {
                self.reader = None;
                return Some(Err(error));
            }
        }
    }
}

/// Open the reader's unnamed portal on the table, in a transaction of its own.
fn declare(reader: &mut Session, request: BranchTable) -> Result<()> {
    reader.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
    // Takes the transaction's snapshot, so the column check and the rows see one state.
    reader.simple_query("SELECT 1")?;
    let env = reader.env.clone().ok_or_else(|| PgError::internal("no catalog on the branch reader"))?;
    for (role, name) in [(request.session_role, request.session_role_name), (request.role, request.role_name)] {
        if env.snapshot().role_by_name(name).is_none_or(|r| r.oid != role) {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("role \"{name}\" does not exist on branch \"{}\"", request.branch)));
        }
    }
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    if request.role == request.session_role {
        reader.simple_query("SET LOCAL ROLE NONE")?;
    } else {
        reader.simple_query(&format!("SET LOCAL ROLE {}", quote(request.role_name)))?;
    }
    let env = reader.env.clone().ok_or_else(|| PgError::internal("no catalog on the branch reader"))?;
    // Types were compared at planning; the column list below covers any change since.
    let rel = resolve_on_branch(&env, &env, request.branch, request.table)?;
    if relation_shape(reader.handle.shared().branch, &rel) != request.shape {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("columns of \"{}\" on branch \"{}\" changed after the statement was planned", request.table, request.branch),
        ));
    }
    let schema = env
        .snapshot()
        .namespace(rel.namespace)
        .map(|n| n.name.clone())
        .ok_or_else(|| PgError::internal("namespace of the relation not found"))?;
    let columns: Vec<String> = rel.columns.iter().filter(|c| !c.dropped).map(|c| quote(&c.name)).collect();
    let select = format!("SELECT {} FROM {}.{}", columns.join(", "), quote(&schema), quote(&rel.name));
    // A portal runs its plan as rows are asked for; a SQL cursor would collect them all first.
    reader.parse("", &select, &[])?;
    reader.bind("", "", &[], &[], &[])
}

/// The handle an environment carries.
pub(crate) fn catalogs(db: &Database, search_path: &SearchPath, user: Oid, database: Oid) -> Arc<dyn BranchCatalogs> {
    Arc::new(Catalogs { db: db.clone(), search_path: search_path.clone(), user, database })
}
