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

/// The relation whose privileges decide what a rejected row of `td` shows, with the columns the statement
/// writes: the target of the running statement when `td` is it or one of its children, else `td`.
fn target<'e>(ex: &'e Executor, td: &TableDesc) -> Option<(&'e Relation, &'e [i16])> {
    let snap = ex.cx.se.env.snapshot();
    let running = ex.cx.stmt.written.last().filter(|(oid, _)| *oid == td.oid || snap.inheritance_tree(*oid).contains(&td.oid));
    match running {
        Some((oid, written)) => Some((snap.relation(*oid)?, written)),
        None => Some((snap.relation(td.oid)?, &[])),
    }
}

/// DETAIL of a rejected new row of `td`: all of it, or the columns that the statement writes or the
/// current user may read. `None`: nothing. A row of a child table reads as one of the statement's target
/// (PG `ExecConstraints`: `ri_RootResultRelInfo`), without the columns only the child has.
pub(crate) fn failing_row(ex: &Executor, td: &TableDesc, row: &[pgarbor_types::Datum]) -> Result<Option<String>> {
    let io = ex.cx.se.io_ctx();
    let cols = td.desc_cols();
    let shown = |desc: String| Some(format!("Failing row contains {desc}."));
    let Some((rel, written)) = target(ex, td) else { return Ok(shown(row_description(&io, &cols, row)?)) };
    let Some(all) = reads_table(ex, rel)? else { return Ok(None) };
    if all && rel.oid == td.oid {
        return Ok(shown(row_description(&io, &cols, row)?));
    }
    let (mut names, mut kept, mut values) = (Vec::new(), Vec::new(), Vec::new());
    for column in rel.columns.iter().filter(|c| !c.dropped) {
        let own = td.cols.iter().zip(&cols).zip(row).find(|((c, _), _)| !c.dropped && c.name == column.name);
        let Some(((_, desc), value)) = own else { continue };
        if all || written.contains(&column.attnum) || selects(ex, rel.oid, &[column.attnum])? {
            names.push(column.name.as_str());
            kept.push(*desc);
            values.push(value.clone());
        }
    }
    let values = row_description(&io, &kept, &values)?;
    Ok(match (all, names.is_empty()) {
        (true, _) => shown(values),
        (false, true) => None,
        (false, false) => shown(format!("({}) = {values}", names.join(", "))),
    })
}

/// `e` with DETAIL `detail`, or without one.
pub(crate) fn with_detail(mut e: PgError, detail: Option<String>) -> PgError {
    e.detail = detail;
    e
}
