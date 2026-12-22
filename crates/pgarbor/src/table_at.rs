//! `pgarbor_table_at`: read a table through a short read-only session on another branch, so that
//! branch's visibility, row security, privileges and types apply.

use std::sync::Arc;

use pgarbor_catalog::branch_read::{relation_shape, resolve_on_branch, BranchCatalogs};
use pgarbor_catalog::session::BranchTable;
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

use crate::database::Database;
use crate::session::Session;
use crate::types::{SessionOptions, StatementResult};

#[derive(Debug)]
struct Catalogs {
    db: Database,
    search_path: SearchPath,
    user: Oid,
}

impl BranchCatalogs for Catalogs {
    fn env(&self, branch: &str) -> Result<CatalogEnv> {
        CatalogEnv::new(crate::bootstrap::read_catalog(&self.db, &pgarbor_branches::BranchRef::name(branch))?.1, &self.search_path, self.user)
    }
}

/// Rows fetched between checks for a cancel request.
const BATCH: usize = 1000;

pub(crate) fn read(
    db: &Database,
    settings: Vec<(String, String)>,
    current: &str,
    check_interrupts: &dyn Fn() -> Result<()>,
    request: BranchTable,
) -> Result<Vec<Datum>> {
    let branch = request.branch;
    // A second session on this branch could wait forever on locks this one holds.
    if branch == current {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("pgarbor_table_at cannot read the current branch \"{branch}\""),
        )
        .with_hint("Query the table directly."));
    }
    // A role of the same name created separately is a different role.
    let theirs = crate::bootstrap::read_catalog(db, &pgarbor_branches::BranchRef::name(branch))?.1.role_by_name(request.role_name).map(|r| r.oid);
    if theirs != Some(request.role) {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("role \"{}\" does not exist on branch \"{branch}\"", request.role_name),
        ));
    }
    let mut startup_gucs = settings;
    startup_gucs.push(("default_transaction_read_only".to_string(), "on".to_string()));
    let opts = SessionOptions { user: request.role_name.to_string(), startup_gucs, ..SessionOptions::default() };
    let mut reader = crate::bootstrap::connect_internal(db, &pgarbor_branches::BranchRef::name(branch), opts)?;
    rows(&mut reader, check_interrupts, request)
}

fn rows(reader: &mut Session, check_interrupts: &dyn Fn() -> Result<()>, request: BranchTable) -> Result<Vec<Datum>> {
    reader.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
    // Takes the transaction's snapshot, so the column check and the rows see one state.
    reader.simple_query("SELECT 1")?;
    let env = reader.env.clone().ok_or_else(|| PgError::internal("no catalog on the branch reader"))?;
    // Types were compared at planning; the column list below covers any change since.
    let rel = resolve_on_branch(&env, &env, request.branch, request.table)?;
    if relation_shape(&rel) != request.shape {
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
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let columns: Vec<String> = rel.columns.iter().filter(|c| !c.dropped).map(|c| quote(&c.name)).collect();
    reader.simple_query(&format!(
        "DECLARE pgarbor_table_at NO SCROLL CURSOR FOR SELECT {} FROM {}.{}",
        columns.join(", "),
        quote(&schema),
        quote(&rel.name)
    ))?;
    let fetch = format!("FETCH {BATCH} FROM pgarbor_table_at");
    let mut out = Vec::new();
    loop {
        check_interrupts()?;
        let Some(StatementResult::Rows { rows, .. }) = reader.simple_query(&fetch)?.pop().map(|o| o.result) else {
            return Err(PgError::internal("FETCH returned no rows result"));
        };
        let last = rows.len() < BATCH;
        out.extend(rows.into_iter().map(Datum::Record));
        if last {
            return Ok(out);
        }
    }
}

/// The handle an environment carries.
pub(crate) fn catalogs(db: &Database, search_path: &SearchPath, user: Oid) -> Arc<dyn BranchCatalogs> {
    Arc::new(Catalogs { db: db.clone(), search_path: search_path.clone(), user })
}
