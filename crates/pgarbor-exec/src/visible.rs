//! Which values of a row an error message may show. A role that writes through a view, or holds column
//! privileges only, must not learn the rest of the row from a constraint violation.
//! PG references: `execMain.c` (`ExecBuildSlotValueDescription`), `genam.c`
//! (`BuildIndexValueDescription`), `execPartition.c` (`ExecBuildSlotPartitionKeyDescription`),
//! `ri_triggers.c` (`ri_ReportViolation`).
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::Relation;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::rls;

use crate::error::row_description;
use crate::perm;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// `Some(false)` / `Some(true)`: `SELECT` on the whole of `rel` is missing / held. `None`: row-level
/// security applies to the current user, who may see nothing.
fn reads_table(ex: &Executor, rel: &Relation) -> Result<Option<bool>> {
    let env = &ex.cx.se.env;
    if rls::enabled(env, rel, env.current_user())? {
        return Ok(None);
    }
    selects(ex, rel.oid, &[]).map(Some)
}

fn selects(ex: &Executor, rel: Oid, columns: &[i16]) -> Result<bool> {
    match perm::require_relation_privilege(&ex.cx.se, rel, acl_mode::SELECT, columns) {
        Ok(()) => Ok(true),
        Err(e) if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the current user may read `columns` of table `oid` (`None`: an expression, which takes the
/// privilege on the whole table).
pub(crate) fn key(ex: &Executor, oid: Oid, columns: impl IntoIterator<Item = Option<i16>>) -> Result<bool> {
    let Some(rel) = ex.cx.se.env.snapshot().relation(oid) else { return Ok(true) };
    Ok(match reads_table(ex, rel)? {
        None => false,
        Some(true) => true,
        Some(false) => match columns.into_iter().collect::<Option<Vec<i16>>>() {
            Some(columns) => !columns.is_empty() && selects(ex, oid, &columns)?,
            None => false,
        },
    })
}

/// The target of the running statement when `td` is it or one of its children, with the columns the
/// statement writes. A foreign key action changes other tables, as their owner in PG: `None`.
fn target<'e>(ex: &'e Executor, td: &TableDesc) -> Option<(&'e Relation, &'e [i16])> {
    let snap = ex.cx.se.env.snapshot();
    let (oid, written) = ex.cx.stmt.written.last()?;
    (*oid == td.oid || snap.inheritance_tree(*oid).contains(&td.oid)).then_some(())?;
    Some((snap.relation(*oid)?, written))
}

/// [`key`] for a row the running statement stores in `td`.
pub(crate) fn stored_key(ex: &Executor, td: &TableDesc, columns: impl IntoIterator<Item = Option<i16>>) -> Result<bool> {
    match target(ex, td) {
        Some(_) => key(ex, td.oid, columns),
        None => Ok(true),
    }
}

/// DETAIL of a rejected new row of `td`: all of it, or the columns that the statement writes or the
/// current user may read. `None`: nothing.
pub(crate) fn failing_row(ex: &Executor, td: &TableDesc, row: &[pgarbor_types::Datum]) -> Result<Option<String>> {
    let io = ex.cx.se.io_ctx();
    let cols = td.desc_cols();
    let shown = |desc: String| Some(format!("Failing row contains {desc}."));
    let Some((rel, written)) = target(ex, td) else { return Ok(shown(row_description(&io, &cols, row)?)) };
    match reads_table(ex, rel)? {
        None => return Ok(None),
        Some(true) => return Ok(shown(row_description(&io, &cols, row)?)),
        Some(false) => {}
    }
    let (mut names, mut kept, mut values) = (Vec::new(), Vec::new(), Vec::new());
    for ((col, desc), value) in td.cols.iter().zip(&cols).zip(row).filter(|((col, _), _)| !col.dropped) {
        // A child table can have the column at another position.
        let Some(attnum) = rel.columns.iter().find(|c| !c.dropped && c.name == col.name).map(|c| c.attnum) else { continue };
        if written.contains(&attnum) || selects(ex, rel.oid, &[attnum])? {
            names.push(col.name.as_str());
            kept.push(*desc);
            values.push(value.clone());
        }
    }
    if names.is_empty() {
        return Ok(None);
    }
    Ok(shown(format!("({}) = {}", names.join(", "), row_description(&io, &kept, &values)?)))
}

/// `e` with DETAIL `detail`, or without one.
pub(crate) fn with_detail(mut e: PgError, detail: Option<String>) -> PgError {
    e.detail = detail;
    e
}
