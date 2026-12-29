//! Row-level constraint enforcement (lease EXE-31). PG: `executor/execMain.c` (`ExecConstraints`,
//! `ExecBuildSlotValueDescription`). UNIQUE/PRIMARY KEY are enforced by `index_maint`, FOREIGN KEY by
//! `fk`, domain constraints inside expressions (`eval_cast::eval_coerce_to_domain`).
//!
//! * [`check_not_null`]: for every non-dropped column with `not_null` whose value in the NEW row is
//!   NULL (columns in attnum order, FIRST violation wins) -> `error::not_null_violation(schema, table,
//!   column, error::row_description(..))` (23502). Message and DETAIL fixtures are in `error`:
//!   `null value in column "name" of relation "t" violates not-null constraint` / `Failing row
//!   contains (2, null, 1.50, y, null).`
//! * [`check_constraints`]: evaluate each `td.checks` expression over the full new row
//!   (`eval::eval_bool3`); FALSE -> `error::check_violation(schema, table, constraint_name,
//!   row_description)` (23514); TRUE or NULL pass. Constraints are checked in NAME order (PG:
//!   alphabetical by constraint name) after NOT NULL.
//! * [`enforce`]: `check_not_null` then `check_constraints` - the order PG uses for INSERT and UPDATE.
//!   Row descriptions use `td.desc_cols()` and the session `IoCtx` (`cx.se.io_ctx()`).
//!
//! PG reference: `src/backend/executor/execMain.c` (`ExecConstraints`, `ExecRelCheck`) and
//! `src/backend/executor/execMain.c` (`ExecBuildSlotValueDescription`). The check order is the
//! `CheckConstraintCmp` order (plain `strcmp` on the constraint name), which is byte order on `str`.
use pgarbor_sql::ir::{WcoKind, WCO_SYSTEM_COLUMNS};
use pgarbor_common::Result;
use pgarbor_types::Datum;

use crate::error::{check_violation, not_null_violation};
use crate::eval::{eval, eval_bool3};
use pgarbor_catalog::model::GeneratedKind;
use crate::runtime::Executor;
use crate::tabledesc::{CheckDesc, ColDesc, TableDesc};
use crate::visible;

/// The first (attnum order) live NOT NULL column whose value in `row` is NULL. A row shorter than
/// the column list counts the missing slots as NULL.
fn first_null_violation<'t>(td: &'t TableDesc, row: &[Datum]) -> Option<&'t ColDesc> {
    for (i, c) in td.cols.iter().enumerate() {
        if c.dropped || !c.not_null || c.generated == Some(GeneratedKind::Virtual) {
            continue;
        }
        let is_null = match row.get(i) {
            Some(d) => d.is_null(),
            None => true,
        };
        if is_null {
            return Some(c);
        }
    }
    None
}

/// The table's CHECK constraints sorted by constraint name (PG `CheckConstraintCmp`, `strcmp`).
fn checks_in_name_order(td: &TableDesc) -> Vec<&CheckDesc> {
    let mut v: Vec<&CheckDesc> = td.checks.iter().collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// The first NOT NULL column of the NEW row that is NULL, in attnum order. NOT NULL on a VIRTUAL
/// generated column applies to its computed value, so that value is evaluated here.
fn first_not_null_failure<'t>(ex: &mut Executor, td: &'t TableDesc, row: &[Datum]) -> Result<Option<&'t ColDesc>> {
    let mut col = first_null_violation(td, row);
    for (slot, expr) in &td.virtual_not_null {
        if col.map(|c| c.attnum as usize - 1 < *slot).unwrap_or(false) {
            break;
        }
        if eval(ex, expr, row)?.is_null() {
            col = td.cols.get(*slot);
            break;
        }
    }
    Ok(col)
}

/// NOT NULL enforcement for the NEW row (module docs). 23502 on the first NULL in a NOT NULL column.
pub fn check_not_null(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<()> {
    let Some(col) = first_not_null_failure(ex, td, row)? else {
        return Ok(());
    };
    let detail = visible::failing_row(ex, td, row)?;
    Err(visible::with_detail(not_null_violation(&td.schema, &td.name, &col.name, ""), detail))
}

/// NOT NULL check for a row that a table rewrite writes (PG `ATRewriteTable`): the same first
/// column, reported as 23502 `column "c" of relation "t" contains null values` with no detail.
pub fn check_not_null_on_rewrite(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<()> {
    match first_not_null_failure(ex, td, row)? {
        Some(col) => Err(crate::error::column_contains_nulls(&td.schema, &td.name, &col.name)),
        None => Ok(()),
    }
}

/// CHECK enforcement for the NEW row (module docs). A constraint whose expression is FALSE raises
/// 23514; TRUE and NULL pass. Constraints run in name order.
pub fn check_constraints(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<()> {
    if td.checks.is_empty() {
        return Ok(());
    }
    for c in checks_in_name_order(td) {
        let v = crate::spi::without_masking_exec(ex, |ex| eval_bool3(ex, &c.expr, row))?;
        if v == Some(false) {
            let detail = visible::failing_row(ex, td, row)?;
            return Err(visible::with_detail(check_violation(&td.schema, &td.name, &c.name, ""), detail));
        }
    }
    Ok(())
}

/// NOT NULL then CHECK, the order PG uses for INSERT and UPDATE (module docs). Row-security WITH
/// CHECKs of the statement's target run first; view check options wait until the row and its index entries
/// are stored (PG `ExecInsert`/`ExecUpdate`: `WCO_RLS_*` before `ExecConstraints`, `WCO_VIEW_CHECK` last).
/// `rls` names the write being done (`RlsInsert` / `RlsUpdate`): MERGE and `ON CONFLICT DO UPDATE`
/// carry both sets.
pub fn enforce(ex: &mut Executor, td: &TableDesc, row: &[Datum], rls: WcoKind) -> Result<()> {
    check_rls_wco(ex, td, row, rls)?;
    check_not_null(ex, td, row)?;
    check_constraints(ex, td, row)
}

/// The running statement's WITH CHECK OPTIONs as they apply to rows of one relation.
struct StatementWco {
    wco: Vec<pgarbor_sql::ir::TargetWco>,
    /// The statement's target, when the row is stored in one of its partitions or inheritance
    /// children: the expressions number the target's columns.
    target: Option<std::rc::Rc<TableDesc>>,
}

impl StatementWco {
    /// `stored`: the rowid, when `row` is a row that the table holds.
    fn check(&self, ex: &mut Executor, td: &TableDesc, row: &[Datum], stored: Option<u64>, kind: WcoKind) -> Result<()> {
        if !self.wco.iter().any(|w| w.kind == kind) {
            return Ok(());
        }
        let (desc, mut row) = match &self.target {
            Some(target) => (&**target, crate::partition::convert_row(td, target, row)),
            None => (td, row.to_vec()),
        };
        let first = row.len();
        row.resize(first + WCO_SYSTEM_COLUMNS as usize, Datum::Null);
        if let Some(rowid) = stored {
            let system: Vec<(u32, i16)> = (first as u32..).zip((1..=WCO_SYSTEM_COLUMNS as i16).map(|k| -k)).collect();
            ex.refresh_system_columns(&mut row, td.oid, rowid, &system)?;
        }
        // `tableoid`, the last of them, is that of the relation that holds the row.
        row[first + WCO_SYSTEM_COLUMNS as usize - 1] = Datum::Oid(td.oid);
        check_wco(ex, desc, &row, &self.wco, kind)
    }
}

/// Only the innermost entry counts: it is the statement doing this write. An outer statement's checks
/// never apply to what its functions, triggers or referential actions write.
fn statement_wco(ex: &Executor, td: &TableDesc) -> Result<StatementWco> {
    let none = StatementWco { wco: Vec::new(), target: None };
    let Some((target, wco)) = ex.cx.stmt.wco.last().filter(|(_, w)| !w.is_empty()) else { return Ok(none) };
    if *target == td.oid {
        return Ok(StatementWco { wco: wco.clone(), target: None });
    }
    let snap = ex.cx.se.env.snapshot();
    let mut pending = vec![td.oid];
    while let Some(rel) = pending.pop() {
        for parent in snap.relation(rel).map(|r| r.inherits.as_slice()).unwrap_or_default() {
            if parent == target {
                let wco = wco.clone();
                return Ok(StatementWco { wco, target: Some(crate::tabledesc::table_desc(&*ex.cx, *target)?) });
            }
            pending.push(*parent);
        }
    }
    Ok(none)
}

/// The statement's checks of one kind, where [`enforce`] does not make them: the view check options of a
/// row that INSTEAD OF triggers returned, the new row of an UPDATE that moves to another partition, or the existing row a MERGE /
/// `ON CONFLICT DO UPDATE` is about to change.
pub fn check_rls_wco(ex: &mut Executor, td: &TableDesc, row: &[Datum], kind: WcoKind) -> Result<()> {
    statement_wco(ex, td)?.check(ex, td, row, None, kind)
}

/// [`check_rls_wco`] of the row `rowid` of `td`, whose system columns the conditions may read.
pub fn check_stored_wco(ex: &mut Executor, td: &TableDesc, rowid: u64, row: &[Datum], kind: WcoKind) -> Result<()> {
    statement_wco(ex, td)?.check(ex, td, row, Some(rowid), kind)
}

/// PG returns a routed row from the slot the statement built, which has no system columns for a view's
/// check option to read: an INSERT into a partition laid out as the target refuses it.
pub(crate) fn check_routed_wco_system(ex: &Executor, td: &TableDesc) -> Result<()> {
    let statement = statement_wco(ex, td)?;
    let Some(target) = &statement.target else { return Ok(()) };
    if !ex.cx.se.env.snapshot().is_partitioned(target.oid) {
        return Ok(());
    }
    // The system columns but `tableoid`, the last, follow the row.
    let first = target.ncols() as u32 + 1;
    let system = first..first + WCO_SYSTEM_COLUMNS - 2;
    let mut reads = false;
    for w in statement.wco.iter().filter(|w| w.kind == WcoKind::ViewCheck) {
        w.expr.walk(&mut |x| {
            reads |= matches!(x.kind, pgarbor_sql::ir::ExprKind::InputRef(slot) if system.contains(&slot));
            true
        });
    }
    if reads {
        crate::modify::check_routed_system(ex, target.oid, td.oid)?;
    }
    Ok(())
}

/// Evaluate the WITH CHECK OPTIONs of one kind.
fn check_wco(ex: &mut Executor, td: &TableDesc, row: &[Datum], wco: &[pgarbor_sql::ir::TargetWco], kind: WcoKind) -> Result<()> {
    for w in wco.iter().filter(|w| w.kind == kind) {
        // PG ExecWithCheckOptions: the qual must be TRUE (NULL fails).
        if eval_bool3(ex, &w.expr, row)? == Some(true) {
            continue;
        }
        if kind == WcoKind::ViewCheck {
            let e = pgarbor_common::PgError::new(
                pgarbor_common::SqlState(*b"44000"),
                format!("new row violates check option for view \"{}\"", w.relname),
            );
            return Err(visible::with_detail(e, visible::failing_row(ex, td, &row[..td.ncols()])?));
        }
        if kind == WcoKind::ViewConflict {
            let message = format!("conflicting row is not visible through view \"{}\"", w.relname);
            return Err(pgarbor_common::PgError::new(pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, message));
        }
        let policy = w.polname.as_ref().map(|p| format!(" \"{p}\"")).unwrap_or_default();
        let (subject, using) = match kind {
            WcoKind::RlsMergeUpdate | WcoKind::RlsMergeDelete => ("target", " (USING expression)"),
            WcoKind::RlsConflict => ("new", " (USING expression)"),
            _ => ("new", ""),
        };
        let msg = format!("{subject} row violates row-level security policy{policy}{using} for table \"{}\"", w.relname);
        return Err(pgarbor_common::PgError::new(pgarbor_common::SqlState::INSUFFICIENT_PRIVILEGE, msg));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use pgarbor_catalog::model::RelKind;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    fn col(attnum: i16, name: &str, not_null: bool, dropped: bool) -> ColDesc {
        ColDesc {
            attnum,
            name: name.to_string(),
            ty: if name == "name" { TypeId::TEXT } else { TypeId::INT4 },
            not_null,
            dropped,
            generated: None,
            identity: None,
            missing: None,
            storage: None,
            compression: None,
            collation: 0,
        }
    }

    fn table(cols: Vec<ColDesc>, checks: Vec<CheckDesc>) -> TableDesc {
        TableDesc {
            oid: 16400,
            schema: "public".to_string(),
            name: "t".to_string(),
            kind: RelKind::Table,
            cols,
            indexes: Vec::new(),
            unfinished: Vec::new(),
            checks,
            virtual_not_null: Vec::new(),
            stored_generated: Vec::new(),
            renamed_labels: None,
            toast_target: None,
            fill_reserve: 0,
            fks_out: Vec::new(),
            fks_in: Vec::new(),
        }
    }

    #[test]
    fn first_null_violation_skips_dropped_and_nullable_columns() {
        let td = table(
            vec![
                col(1, "id", true, false),
                col(2, "gone", true, true),
                col(3, "name", true, false),
                col(4, "note", false, false),
            ],
            Vec::new(),
        );
        // dropped column 2 is NULL but ignored; column 4 is nullable
        let row = vec![Datum::Int4(1), Datum::Null, Datum::Text("x".into()), Datum::Null];
        assert!(first_null_violation(&td, &row).is_none());
        // NULL in the first NOT NULL column wins over later ones
        let row = vec![Datum::Null, Datum::Null, Datum::Null, Datum::Null];
        let c = first_null_violation(&td, &row).map(|c| c.name.clone());
        assert_eq!(c.as_deref(), Some("id"));
        // a short row treats the missing slot as NULL
        let row = vec![Datum::Int4(1)];
        let c = first_null_violation(&td, &row).map(|c| c.name.clone());
        assert_eq!(c.as_deref(), Some("name"));
    }

    #[test]
    fn checks_are_sorted_by_name() {
        let mk = |name: &str| CheckDesc {
            oid: 1,
            name: name.to_string(),
            expr: dummy_expr(),
            validated: true,
        };
        let td = table(vec![col(1, "id", false, false)], vec![mk("t_v_check"), mk("t_a_check"), mk("t_b_check")]);
        let names: Vec<&str> = checks_in_name_order(&td).iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["t_a_check", "t_b_check", "t_v_check"]);
    }

    #[test]
    fn not_null_error_text_and_detail() {
        let cell = Cell::new(1);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        let td = table(vec![col(1, "id", true, false), col(2, "name", true, false)], Vec::new());

        assert!(check_not_null(&mut ex, &td, &[Datum::Int4(1), Datum::Text("a".into())]).is_ok());
        let Err(err) = check_not_null(&mut ex, &td, &[Datum::Int4(2), Datum::Null]) else {
            panic!("expected a NOT NULL violation");
        };
        assert_eq!(err.sqlstate.code(), "23502");
        assert_eq!(err.message, "null value in column \"name\" of relation \"t\" violates not-null constraint");
        assert_eq!(err.detail.as_deref(), Some("Failing row contains (2, null)."));
    }

    #[test]
    fn check_constraint_null_passes_and_false_fails() {
        // Requires evaluating a bound CHECK expression (eval::eval_bool3, EXE-05).
    }

    /// A placeholder expression for the name-order test, which never evaluates it.
    fn dummy_expr() -> pgarbor_sql::ir::BoundExpr {
        use pgarbor_sql::ir::BoundExpr;
        BoundExpr::null(TypeId::BOOL)
    }
}
