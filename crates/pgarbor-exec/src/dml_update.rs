//! UPDATE row processing (lease EXE-28, sonnet, north-star). PG: `nodeModifyTable.c`
//! (`ExecUpdate`, `ExecUpdateAct`, EvalPlanQual), `execIndexing.c`. Spec: plan.rs `UpdateSpec`.
//!
//! ## Input and identity
//! The ModifyTable input row is `table row (ncols) ++ rowid ++ extra FROM columns`;
//! `rowid = input[rowid_slot]` (a `ctid`, `tid::to_rowid`). The first `ncols` slots are the old row image as
//! seen by the statement snapshot.
//!
//! ## `update_one` (one input row)
//! 1. `rowstore::lock_row(ex, td, rowid, ForNoKeyUpdate, Block)` (`ForUpdate` if it gives a
//!    key column of a unique index or a foreign key another value). Outcomes:
//!    * `Gone` -> skip the row (concurrently deleted); returns `None`.
//!    * `Current(img)` -> old image `img`.
//!    * `Changed(latest)` (READ COMMITTED) -> EvalPlanQual per [`EpqPolicy`]: if `policy.quals` is `None`
//!      (joins / FROM) run the plan again ([`rerun_input`]), or return 40001 if it cannot;
//!      else evaluate every qual over `latest` (`eval::eval_qual`); any false -> skip the row (`None`);
//!      otherwise rebuild the input row as `latest ++ rowid ++ <extra columns unchanged>` and continue
//!      with `latest` as the old image (assignments are re-evaluated against it).
//! 2. [`build_new_row`]: evaluate the assignments over the input row; apply to a copy of the old image;
//!    `SetToDefault{attnum}` that survives in an assignment expression is replaced by the evaluated
//!    column default (`ModifyTarget.meta.columns[attnum-1].default`, NULL if none). Stored
//!    generated columns are computed once, after the BEFORE ROW triggers.
//! 3. If the new row is identical to the old row (all slots `not_distinct`) the row is STILL counted and
//!    written (PG writes a new tuple version); skipping index maintenance is allowed.
//! 4. [`apply_update`]: `constraints::enforce` -> `rowstore::write_row` (same rowid) ->
//!    `index_maint::update_entries(.., modified_cols)` -> `after::queue_row_events`. Returns the new image.
//!    A target row matched by SEVERAL input rows is updated once (first match): the caller
//!    (`modify`) dedups by rowid before calling.
use pgarbor_common::{PgError, Result, RowHeader};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{ModifyTarget, UpdateSpec};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use crate::error;
use crate::eval;
use crate::rowstore::{self, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

#[path = "dml_update_write.rs"]
mod write;
pub use write::{apply_update, build_new_row, recompute_generated};
pub(crate) use write::{slot, store_update, trigger_columns, written_columns};
use write::{assignment_value, serialization_failure, update_in_place_with};

/// Small inline list of attribute numbers to avoid heap allocation on common PK UPDATEs.
enum SmallCols {
    Inline { buf: [i16; 8], len: usize },
    Heap(Vec<i16>),
}

impl SmallCols {
    fn as_slice(&self) -> &[i16] {
        match self {
            SmallCols::Inline { buf, len } => &buf[..*len],
            SmallCols::Heap(v) => v.as_slice(),
        }
    }

    fn from_iter(iter: impl Iterator<Item = i16>) -> Self {
        let mut buf = [0i16; 8];
        let mut len = 0usize;
        let mut heap: Option<Vec<i16>> = None;
        for col in iter {
            if let Some(v) = heap.as_mut() {
                v.push(col);
            } else if len < buf.len() {
                buf[len] = col;
                len += 1;
            } else {
                let mut v = Vec::with_capacity(16);
                v.extend_from_slice(&buf);
                v.push(col);
                heap = Some(v);
            }
        }
        match heap {
            Some(v) => SmallCols::Heap(v),
            None => SmallCols::Inline { buf, len },
        }
    }
}

/// How to handle a concurrently changed row under READ COMMITTED (EvalPlanQual lite).
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct EpqPolicy {
    /// Qualifications to re-check against the latest row version (expressions over a TABLE row,
    /// `InputRef(attnum-1)`); `None` for joins, which use `again`, else 40001.
    pub quals: Option<Vec<BoundExpr>>,
    /// The writer is a MERGE, which names its change differently in 27000 errors.
    pub merge: bool,
    /// Input slots of the target's system columns, with their `attnum`.
    pub system: Vec<(u32, i16)>,
    /// Instead of `quals` for a target whose rows are read from several tables: the conditions on the rows
    /// of each, by table. A table that is not listed is one EPQ does not support.
    pub members: Vec<(pgarbor_common::Oid, MemberQuals)>,
    /// For a target that is joined, which `quals` and `members` do not describe: the plan below, to run
    /// again with the latest version of the target row.
    pub join: Option<std::rc::Rc<crate::recheck::Recheck>>,
}

/// The conditions of a scan of one inheritance member (or of the target itself, among its members).
#[derive(Clone, Debug, Default)]
pub struct MemberQuals {
    /// Over what the scan returns: the member's row, its `ctid` and the system columns `system`.
    pub scan: Vec<BoundExpr>,
    pub system: Vec<i16>,
    /// Over the ModifyTable input row, which has the target's layout.
    pub above: Vec<BoundExpr>,
}

impl EpqPolicy {
    pub fn member(&self, table: pgarbor_common::Oid) -> Option<&MemberQuals> {
        self.members.iter().find(|(oid, _)| *oid == table).map(|(_, quals)| quals)
    }
}

/// The row-lock mode an UPDATE of `spec` takes on its target row before it computes the new one:
/// `ForUpdate` when it may change a key column ([`TableDesc::key_columns`]) or one a foreign key references,
/// else `ForNoKeyUpdate`. PG `heap_update` compares the values, so `SET id = $1` with the value the row has
/// does not count. `old`: the target's columns as the plan read them, if at hand. A concurrent change or a
/// BEFORE trigger can still change the key: [`store_update`] then takes the stronger lock.
pub fn update_lock_mode(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    old: Option<&[Datum]>,
) -> Result<LockMode> {
    member_lock_mode(ex, td, td, target, spec, old)
}

/// [`update_lock_mode`] for a row that `mtd` stores, a member of the target `td` (or `td` itself): the keys are
/// those of the relation that stores the row. `spec` and `old` are in the target's layout.
pub(crate) fn member_lock_mode(
    ex: &mut Executor,
    td: &TableDesc,
    mtd: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    old: Option<&[Datum]>,
) -> Result<LockMode> {
    let is_key = |c: i16| {
        let stored = if mtd.oid == td.oid {
            Some(c)
        } else {
            let column = usize::try_from(c - 1).ok().and_then(|i| td.cols.get(i));
            column.and_then(|column| mtd.col_by_name(&column.name)).map(|column| column.attnum)
        };
        stored.is_some_and(|c| mtd.key_columns().any(|k| k == c) || mtd.fks_in.iter().any(|f| f.ref_cols.contains(&c)))
    };
    if spec.generated.iter().any(|(c, _)| is_key(*c)) {
        return Ok(LockMode::ForUpdate);
    }
    for (c, expr) in spec.assignments.iter().filter(|(c, _)| is_key(*c)) {
        // Only what costs nothing to compute twice.
        let plain = matches!(expr.kind, ExprKind::Const(_) | ExprKind::Param(_) | ExprKind::InputRef(_));
        let Some(old) = old.filter(|_| plain) else { return Ok(LockMode::ForUpdate) };
        if old.get(slot(*c, td.ncols())?) != Some(&assignment_value(ex, target, expr, old)?) {
            return Ok(LockMode::ForUpdate);
        }
    }
    Ok(LockMode::ForNoKeyUpdate)
}

pub fn update_one(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    policy: &EpqPolicy,
    input: &[Datum],
    rowid: u64,
) -> Result<Option<(Vec<Datum>, Vec<Datum>)>> {
    let n = td.ncols();
    let mode = update_lock_mode(ex, td, target, spec, Some(input))?;

    let change = if policy.merge { "updated or deleted" } else { "updated" };
    // PG `GetTupleForTrigger` always says "updated".
    let has_trigger = crate::triggers::has_row_before(ex.cx, td.oid, pgarbor_catalog::model::object::TriggerEvent::Update);
    rowstore::check_not_self_modified(ex, td.oid, rowid, if has_trigger { "updated" } else { change })?;

    // `eval_input` is `Some` only when EvalPlanQual rebuilt the input row from the latest image.
    // PG has a transaction id before it waits.
    ex.txn().write_xid();
    // PG computes the new row before it tries to write it (`ExecUpdate` gets the projected tuple). When another
    // transaction is in the way the assignments therefore run over the version the statement read, and a
    // second time over the one EvalPlanQual finds: volatile functions and errors show both.
    let mut first: Option<Vec<Datum>> = None;
    let (mut lock, mut locked_header) =
        rowstore::lock_row_with_header(ex, td, rowid, mode, WaitPolicy::SkipLocked)
            .map_err(|e| rowstore::wait_context(ex, e, td, rowid, "updating"))?;
    if matches!(lock, RowLock::NotAvailable | RowLock::Changed(_))
        && let Some(read) = input.get(..n) {
            first = Some(build_new_row(ex, td, target, spec, read, input)?);
        }
    if matches!(lock, RowLock::NotAvailable) {
        (lock, locked_header) = rowstore::lock_row_with_header(ex, td, rowid, mode, WaitPolicy::Block)
            .map_err(|e| rowstore::wait_context(ex, e, td, rowid, "updating"))?;
    }
    let (old_row, eval_input): (Vec<Datum>, Option<Vec<Datum>>) =
        match lock
        {
            RowLock::Gone => return rowstore::check_not_moved(ex, td.oid, rowid).map(|()| None),
            RowLock::Current(img) => (img, None),
            RowLock::NotAvailable => return Err(error::row_lock_not_available(&td.name)),
            RowLock::Changed(latest) => {
                if policy.member(td.oid).is_some() {
                    let lock_req = crate::dml_inherit::MemberLock { mtd: td, policy, rowid, mode };
                    let again = crate::dml_inherit::changed_input(ex, td, lock_req, &latest, input)?;
                    let Some(rebuilt) = again else { return Ok(None) };
                    let locked = LockedRow { rowid, old_row: latest, change };
                    let hints = UpdateHints { has_trigger: Some(has_trigger), ..Default::default() };
                    return update_locked_with(ex, td, target, spec, &rebuilt, locked, hints);
                }
                if let (None, Some(join)) = (&policy.quals, &policy.join) {
                    rowstore::mark_locked(ex, td.oid, rowid, mode)?;
                    let rebuilt = latest_input(ex, td, &policy.system, &latest, input, rowid)?;
                    let Some(rebuilt) = join.run(ex, &rebuilt, input)? else { return Ok(None) };
                    let locked = LockedRow { rowid, old_row: latest, change };
                    let hints = UpdateHints { has_trigger: Some(has_trigger), ..Default::default() };
                    return update_locked_with(ex, td, target, spec, &rebuilt, locked, hints);
                }
                let quals = match &policy.quals {
                    Some(q) => q,
                    None => return Err(serialization_failure()),
                };
                if latest.len() != n {
                    return Err(PgError::internal(format!(
                        "latest image of row {rowid} has {} values, table {} has {n} attributes",
                        latest.len(),
                        td.name
                    )));
                }
                rowstore::mark_locked(ex, td.oid, rowid, mode)?;
                let rebuilt = latest_input(ex, td, &policy.system, &latest, input, rowid)?;
                for q in quals.iter() {
                    if !eval::eval_qual(ex, q, &rebuilt)? {
                        return Ok(None);
                    }
                }
                (latest, Some(rebuilt))
            }
        };

    let safe_locked = !has_trigger && ex.cx.stmt.view.is_none();
    let known_header = locked_header.filter(|_| safe_locked);
    let held_mode = safe_locked.then_some(mode);

    // When no BEFORE trigger or stored generated column can alter a key column, a precomputed
    // `ForNoKeyUpdate` lock mode guarantees no key or FK-referenced column changed.
    let known_mode = (!has_trigger
        && td.stored_generated.is_empty()
        && spec.generated.is_empty()
        && mode == LockMode::ForNoKeyUpdate)
        .then_some(mode);

    // The row did not change after all (the other transaction only locked it, or rolled back).
    if let (None, Some(first)) = (&eval_input, first) {
        let mut new_row = old_row.clone();
        for (attnum, _) in spec.assignments.iter() {
            let idx = slot(*attnum, n)?;
            if let (Some(to), Some(from)) = (new_row.get_mut(idx), first.get(idx)) {
                *to = from.clone();
            }
        }
        let locked = LockedRow { rowid, old_row, change };
        let hints = UpdateHints { has_trigger: Some(has_trigger), known_mode, known_header, held_mode };
        return update_built_with(ex, td, spec, locked, new_row, hints);
    }
    let eval_row: &[Datum] = match &eval_input {
        Some(v) => v.as_slice(),
        None => input,
    };
    let known_mode = known_mode.filter(|_| eval_input.is_none());
    let locked = LockedRow { rowid, old_row, change };
    let hints = UpdateHints { has_trigger: Some(has_trigger), known_mode, known_header, held_mode };
    update_locked_with(ex, td, target, spec, eval_row, locked, hints)
}

/// The columns among `assignments` and `generated` whose new value is never the old one carried over.
pub(crate) fn computed_attnums(assignments: &[(i16, BoundExpr)], generated: &[(i16, BoundExpr)]) -> Vec<i16> {
    let new = assignments.iter().chain(generated).filter(|(attnum, expr)| !may_carry(expr, *attnum));
    new.map(|(attnum, _)| *attnum).collect()
}

fn computed_attnums_inline(assignments: &[(i16, BoundExpr)], generated: &[(i16, BoundExpr)]) -> SmallCols {
    let new = assignments.iter().chain(generated).filter(|(attnum, expr)| !may_carry(expr, *attnum));
    SmallCols::from_iter(new.map(|(attnum, _)| *attnum))
}

/// Whether `expr` over the old row may return the stored value of column `attnum` itself. PostgreSQL
/// keeps a value stored out of line only when the new row holds the old one's pointer.
fn may_carry(expr: &BoundExpr, attnum: i16) -> bool {
    use pgarbor_types::cast::CastStep;
    let carries = |e: &BoundExpr| may_carry(e, attnum);
    match &expr.kind {
        ExprKind::InputRef(slot) => i64::from(*slot) + 1 == i64::from(attnum),
        ExprKind::Case(case) => case.arms.iter().any(|a| carries(&a.result)) || case.default.as_deref().is_some_and(carries),
        ExprKind::Coalesce(args) => args.iter().any(carries),
        ExprKind::MinMax(m) => m.args.iter().any(carries),
        ExprKind::NullIf(n) => carries(&n.left),
        ExprKind::Cast(c) => {
            let passes = |s: &CastStep| matches!(s, CastStep::Relabel | CastStep::Typmod { .. } | CastStep::DomainCheck { .. });
            c.plan.steps.iter().all(passes) && carries(&c.arg)
        }
        ExprKind::CoerceToDomain(c) => carries(&c.arg),
        ExprKind::Collate(c) => carries(&c.arg),
        // A subquery may read the value from the row itself.
        ExprKind::SubLink(_) | ExprKind::SubPlan(_) => true,
        _ => false,
    }
}

/// The input row over again for the version `latest` of its target row: that image, then the input's
/// rowid, system columns (`system`) and extra FROM slots.
pub(crate) fn latest_input(
    ex: &Executor,
    td: &TableDesc,
    system: &[(u32, i16)],
    latest: &[Datum],
    input: &[Datum],
    rowid: u64,
) -> Result<Vec<Datum>> {
    let mut row = latest.to_vec();
    row.extend_from_slice(input.get(td.ncols()..).unwrap_or_default());
    ex.refresh_system_columns(&mut row, td.oid, rowid, system)?;
    Ok(row)
}

/// Precomputed row-lock and trigger state carried from `update_one` into storage writes.
#[derive(Clone, Copy, Default)]
struct UpdateHints {
    has_trigger: Option<bool>,
    known_mode: Option<LockMode>,
    known_header: Option<RowHeader>,
    held_mode: Option<LockMode>,
}

/// Already-locked target row being updated and the command label for self-modification errors.
pub struct LockedRow<'a> {
    pub rowid: u64,
    pub old_row: Vec<Datum>,
    pub change: &'a str,
}

/// Column sets and command label describing a stored UPDATE.
pub(crate) struct UpdateWrite<'a> {
    pub(crate) modified_cols: Option<&'a [i16]>,
    pub(crate) updated: &'a [i16],
    pub(crate) computed: &'a [i16],
    pub(crate) change: &'a str,
}

/// UPDATE of a row this statement has already locked: `row.old_row` is its current image. Evaluates
/// the assignments over `input`, runs BEFORE ROW triggers, and stores the new version. Returns
/// `(old image, stored new image)`, or `None` when a BEFORE ROW trigger skipped the row.
/// `row.change`: see [`store_update`].
pub fn update_locked(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    input: &[Datum],
    row: LockedRow<'_>,
) -> Result<Option<(Vec<Datum>, Vec<Datum>)>> {
    let has_trigger = crate::triggers::has_row_before(ex.cx, td.oid, pgarbor_catalog::model::object::TriggerEvent::Update);
    update_locked_with(ex, td, target, spec, input, row, UpdateHints { has_trigger: Some(has_trigger), ..Default::default() })
}

fn update_locked_with(
    ex: &mut Executor,
    td: &TableDesc,
    target: &ModifyTarget,
    spec: &UpdateSpec,
    input: &[Datum],
    row: LockedRow<'_>,
    hints: UpdateHints,
) -> Result<Option<(Vec<Datum>, Vec<Datum>)>> {
    let new_row = build_new_row(ex, td, target, spec, &row.old_row, input)?;
    update_built_with(ex, td, spec, row, new_row, hints)
}

/// [`update_locked`] once the assignments have run.
fn update_built_with(
    ex: &mut Executor,
    td: &TableDesc,
    spec: &UpdateSpec,
    row: LockedRow<'_>,
    new_row: Vec<Datum>,
    hints: UpdateHints,
) -> Result<Option<(Vec<Datum>, Vec<Datum>)>> {
    let assigned = SmallCols::from_iter(spec.assignments.iter().map(|(attnum, _)| *attnum));
    let computed = computed_attnums_inline(&spec.assignments, &spec.generated);
    let write = UpdateWrite {
        modified_cols: Some(assigned.as_slice()),
        updated: assigned.as_slice(),
        computed: computed.as_slice(),
        change: row.change,
    };
    let stored = update_in_place_with(ex, td, row.rowid, &row.old_row, new_row, write, (false, hints))?;
    Ok(stored.map(|stored| (row.old_row, stored)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::SqlState;

    #[test]
    fn slot_maps_attnum_to_index() {
        assert_eq!(slot(1, 3).unwrap(), 0);
        assert_eq!(slot(3, 3).unwrap(), 2);
    }

    #[test]
    fn slot_rejects_out_of_range_attnums() {
        assert!(slot(0, 3).is_err());
        assert!(slot(-1, 3).is_err());
        assert!(slot(4, 3).is_err());
    }

    #[test]
    fn serialization_failure_message_and_state() {
        let e = serialization_failure();
        assert!(e.sqlstate == SqlState::SERIALIZATION_FAILURE);
        assert_eq!(e.message, "could not serialize access due to concurrent update");
    }

    #[test]
    fn small_cols_handles_inline_and_heap_spill() {
        let inline = SmallCols::from_iter(1..=8);
        assert!(matches!(inline, SmallCols::Inline { len: 8, .. }));
        assert_eq!(inline.as_slice(), &[1, 2, 3, 4, 5, 6, 7, 8]);
        let spilled = SmallCols::from_iter(1..=10);
        assert!(matches!(spilled, SmallCols::Heap(_)));
        assert_eq!(spilled.as_slice(), &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    }
}
