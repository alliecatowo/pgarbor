use std::cmp::Ordering;
use std::collections::VecDeque;
use std::rc::Rc;

use pgarbor_catalog::builtin::relid;
use pgarbor_catalog::row_versions::{RowVersions, FROZEN};
use pgarbor_catalog::vrel::{scan_limit as vrel_scan_limit, scan_stream as vrel_scan_stream, ScanContext, ScanRequest};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::explain_fmt::NodeActual;
use pgarbor_plan::plan::{IndexScan, NodeKind, PlanNode, VirtualScan};
use pgarbor_sql::ir::{BoundExpr, ExprKind as IrKind};
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{tid, Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual};
use crate::exec_session::ExecSessionInfo;
use crate::rowver::{self, CMAX, CMIN, CTID, XMAX, XMIN};
use crate::runtime::{Executor, Row, RowSource, Trail};
use crate::tablesample::Sampler;

use super::{lock_virtual_relation, passes, require_virtual_select};

// ---------------------------------------------------------------------------------------------
// VirtualScan
// ---------------------------------------------------------------------------------------------

/// Pure predicate subset evaluated inside `vrel_scan_stream` without mutably borrowing
/// `Executor`, allowing filtered `LIMIT` queries on virtual catalogs to stop early.
enum PureQual {
    Const(Option<bool>),
    BoolCol(usize),
    IsNull { col: usize, negated: bool },
    Eq { col: usize, ty: TypeId, val: Datum, collation: Oid, negated: bool },
    And(Vec<PureQual>),
    Or(Vec<PureQual>),
    Not(Box<PureQual>),
}

impl PureQual {
    fn eval_three(&self, env: &dyn TypeEnv, row: &[Datum]) -> Result<Option<bool>> {
        match self {
            PureQual::Const(b) => Ok(*b),
            PureQual::BoolCol(col) => match row.get(*col) {
                Some(Datum::Bool(b)) => Ok(Some(*b)),
                Some(Datum::Null) => Ok(None),
                other => Err(PgError::internal(format!("expected bool datum in virtual scan filter, got {other:?}"))),
            },
            PureQual::IsNull { col, negated } => {
                let is_null = row.get(*col).is_some_and(Datum::is_null);
                Ok(Some(if *negated { !is_null } else { is_null }))
            }
            PureQual::Eq { col, ty, val, collation, negated } => {
                if val.is_null() {
                    return Ok(None);
                }
                let lhs = row
                    .get(*col)
                    .ok_or_else(|| PgError::internal(format!("input reference {col} out of range")))?;
                if lhs.is_null() {
                    return Ok(None);
                }
                let eq = with_collation(env, *collation, |env| cmp_datums(env, *ty, lhs, val))? == Ordering::Equal;
                Ok(Some(if *negated { !eq } else { eq }))
            }
            PureQual::And(args) => {
                let mut saw_null = false;
                for arg in args {
                    match arg.eval_three(env, row)? {
                        Some(false) => return Ok(Some(false)),
                        Some(true) => {}
                        None => saw_null = true,
                    }
                }
                Ok(if saw_null { None } else { Some(true) })
            }
            PureQual::Or(args) => {
                let mut saw_null = false;
                for arg in args {
                    match arg.eval_three(env, row)? {
                        Some(true) => return Ok(Some(true)),
                        Some(false) => {}
                        None => saw_null = true,
                    }
                }
                Ok(if saw_null { None } else { Some(false) })
            }
            PureQual::Not(inner) => Ok(inner.eval_three(env, row)?.map(|b| !b)),
        }
    }

    fn matches(&self, env: &dyn TypeEnv, row: &[Datum]) -> Result<bool> {
        Ok(self.eval_three(env, row)? == Some(true))
    }
}

fn is_pure_scalar_eq_type(oid: Oid) -> bool {
    use pgarbor_types::oids;
    matches!(
        oid,
        oids::OID | oids::INT2 | oids::INT4 | oids::INT8 | oids::BOOL | oids::CHAR | oids::TEXT | oids::NAME
    )
}

fn compile_pure_qual(ex: &mut Executor, expr: &BoundExpr) -> Option<PureQual> {
    match &expr.kind {
        IrKind::Const(Datum::Bool(b)) => Some(PureQual::Const(Some(*b))),
        IrKind::Const(Datum::Null) => Some(PureQual::Const(None)),
        IrKind::InputRef(i) if expr.ty == TypeId::BOOL => Some(PureQual::BoolCol(*i as usize)),
        IrKind::NullTest(nt) if !nt.row_semantics => match &nt.arg.kind {
            IrKind::InputRef(i) => Some(PureQual::IsNull { col: *i as usize, negated: !nt.is_null }),
            _ => None,
        },
        IrKind::Bool(b) => match b.op {
            pgarbor_sql::ir::BoolOp::And => {
                let args = b.args.iter().map(|a| compile_pure_qual(ex, a)).collect::<Option<Vec<_>>>()?;
                Some(PureQual::And(args))
            }
            pgarbor_sql::ir::BoolOp::Or => {
                let args = b.args.iter().map(|a| compile_pure_qual(ex, a)).collect::<Option<Vec<_>>>()?;
                Some(PureQual::Or(args))
            }
            pgarbor_sql::ir::BoolOp::Not => {
                let inner = compile_pure_qual(ex, b.args.first()?)?;
                Some(PureQual::Not(Box::new(inner)))
            }
        },
        IrKind::Op(op) if op.op.op < 16384 && op.op.strict && op.args.len() == 2 => {
            let negated = match op.op.name.as_str() {
                "=" => false,
                "<>" => true,
                _ => return None,
            };
            let (lhs, rhs) = (&op.args[0], &op.args[1]);
            let (col, col_ty, val_expr) = match (&lhs.kind, &rhs.kind) {
                (IrKind::InputRef(i), IrKind::Const(_) | IrKind::Param(_)) => (*i as usize, lhs.ty, rhs),
                (IrKind::Const(_) | IrKind::Param(_), IrKind::InputRef(i)) => (*i as usize, rhs.ty, lhs),
                _ => return None,
            };
            let text_pair = matches!(col_ty.oid, pgarbor_types::oids::TEXT | pgarbor_types::oids::NAME)
                && matches!(val_expr.ty.oid, pgarbor_types::oids::TEXT | pgarbor_types::oids::NAME);
            if !is_pure_scalar_eq_type(col_ty.oid) || (col_ty != val_expr.ty && !text_pair) {
                return None;
            }
            let val = eval(ex, val_expr, &[]).ok()?;
            Some(PureQual::Eq {
                col,
                ty: if text_pair { TypeId::TEXT } else { col_ty },
                val,
                collation: op.op.collation,
                negated,
            })
        }
        _ => None,
    }
}

pub(super) struct VirtualScanSource {
    pub(super) oid: Oid,
    /// Relation columns, checked against every produced row.
    pub(super) width: usize,
    /// The index whose conditions and order the rows are to follow.
    pub(super) index: Option<crate::catalog_index::CatalogIndex>,
    /// System columns after them.
    pub(super) system: Vec<i16>,
    /// What `EXPLAIN ANALYZE` measures of the nodes below a bitmap scan of a catalog.
    pub(super) bitmap: Option<BitmapCounts>,
    pub(super) sample: Option<Sampler>,
    pub(super) eq_filters: Vec<(i16, BoundExpr)>,
    pub(super) filter: Option<BoundExpr>,
    /// Optional row cap passed down via [`RowSource::set_tuple_bound`] (when no filter/index/bitmap/CTID).
    pub(super) limit: Option<usize>,
    /// True when `load()` already evaluated `filter` while streaming up to `limit` matching rows.
    pub(super) filter_applied: bool,
    pub(super) locked: bool,
    pub(super) loaded: bool,
    /// The rows read so far, when the scan also goes backwards.
    pub(super) trail: Option<Trail<Row>>,
    pub(super) buf: VecDeque<Row>,
    pub(super) counter: u32,
}

impl VirtualScanSource {
    fn load(&mut self, ex: &mut Executor) -> Result<()> {
        if !self.locked {
            lock_virtual_relation(ex, self.oid)?;
            self.locked = true;
        }
        self.filter_applied = false;
        let mut eq: Vec<(usize, Datum)> = Vec::with_capacity(self.eq_filters.len());
        // The position of a row is its place among all rows.
        let numbered = self.system.contains(&CTID);
        // Every row of the catalog is looked at to count what each index of a bitmap finds, or to sample.
        let all_rows = numbered || self.bitmap.is_some() || self.sample.is_some();
        for (attnum, expr) in self.eq_filters.iter().filter(|_| !all_rows) {
            let value = eval(ex, expr, &[])?;
            // A NULL hint can never match; the complete `filter` is re-applied anyway, so skip it.
            if matches!(value, Datum::Null) {
                continue;
            }
            let idx = usize::try_from(i32::from(*attnum) - 1).map_err(|_| {
                PgError::internal(format!("invalid attribute number {attnum} in virtual relation scan"))
            })?;
            eq.push((idx, value));
        }
        let is_sequence = ex.cx.se.env.snapshot().sequence(self.oid).is_some();
        let mut rows = if is_sequence {
            // `SELECT * FROM seq`: the one-row sequence state (last_value, log_cnt, is_called).
            crate::temp::check_not_other_temp(&ex.cx.se.env, self.oid, "access")?;
            let st = ex.cx.txn.seq_state(self.oid)?;
            vec![vec![Datum::Int8(st.last_value), Datum::Int8(st.log_cnt), Datum::Bool(st.is_called)]]
        } else if let Some(rows) = crate::large_object::catalog_rows(&crate::large_object::AsOfStatement::new(&*ex.cx), self.oid)? {
            rows
        } else {
            if self.index.is_none()
                && self.bitmap.is_none()
                && self.sample.is_none()
                && self.system.is_empty()
                && self.filter.is_some()
                && self.limit.is_some()
            {
                let limit = self.limit.unwrap_or(0);
                if limit == 0 {
                    self.filter_applied = true;
                    Vec::new()
                } else {
                    let filter_expr = self.filter.clone();
                    let pure = filter_expr.as_ref().and_then(|f| compile_pure_qual(ex, f));
                    if let Some(pure) = pure {
                        let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
                        let env = ex.cx.se.env.as_of_snapshot();
                        let ctx = ScanContext { env: &env, session: &info, io_config: &ex.cx.se.io };
                        let width = self.width;
                        let mut matched = Vec::with_capacity(limit.min(64));
                        let mut stream_err: Option<PgError> = None;
                        let stream_res = vrel_scan_stream(&ctx, self.oid, &ScanRequest { eq }, &mut |row| {
                            if row.len() != width {
                                stream_err = Some(PgError::internal(format!(
                                    "virtual relation produced a row of {} values, expected {width}",
                                    row.len(),
                                )));
                                return Ok(std::ops::ControlFlow::Break(()));
                            }
                            match pure.matches(env.as_ref(), &row) {
                                Ok(true) => {
                                    matched.push(row);
                                    if matched.len() >= limit {
                                        Ok(std::ops::ControlFlow::Break(()))
                                    } else {
                                        Ok(std::ops::ControlFlow::Continue(()))
                                    }
                                }
                                Ok(false) => Ok(std::ops::ControlFlow::Continue(())),
                                Err(e) => {
                                    stream_err = Some(e);
                                    Ok(std::ops::ControlFlow::Break(()))
                                }
                            }
                        });
                        if let Some(e) = stream_err {
                            return Err(e);
                        }
                        stream_res?;
                        self.filter_applied = true;
                        matched
                    } else {
                        let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
                        let env = ex.cx.se.env.as_of_snapshot();
                        let ctx = ScanContext { env: &env, session: &info, io_config: &ex.cx.se.io };
                        vrel_scan_limit(&ctx, self.oid, &ScanRequest { eq }, None)?
                    }
                }
            } else {
                let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
                let env = ex.cx.se.env.as_of_snapshot();
                let ctx = ScanContext { env: &env, session: &info, io_config: &ex.cx.se.io };
                let cap = if self.index.is_none()
                    && self.bitmap.is_none()
                    && self.sample.is_none()
                    && self.filter.is_none()
                    && !numbered
                    && eq.len() == self.eq_filters.len()
                {
                    self.limit
                } else {
                    None
                };
                vrel_scan_limit(&ctx, self.oid, &ScanRequest { eq }, cap)?
            }
        };
        if !self.system.is_empty() {
            self.add_system_columns(ex, &mut rows, is_sequence)?;
        }
        if let Some(sample) = &mut self.sample {
            rows = sample.sample_rows(ex, rows)?;
        }
        if let Some(bitmap) = &self.bitmap {
            bitmap.add(ex, &rows)?;
        }
        if let Some(index) = &self.index {
            index.apply(ex, &mut rows)?;
        }
        self.buf = rows.into();
        Ok(())
    }
}

impl VirtualScanSource {
    /// Appends the system columns. A visible catalog row was not ended by anyone, so `xmax` is 0, and
    /// `cmin` and `cmax` show the command that wrote it.
    fn add_system_columns(&self, ex: &Executor, rows: &mut [Row], is_sequence: bool) -> Result<()> {
        let snapshot = ex.cx.se.env.snapshot();
        let versions = RowVersions::new(snapshot, self.oid);
        let by_writer = self.system.iter().any(|a| matches!(*a, XMIN | CMIN | CMAX));
        if by_writer && matches!(self.oid, relid::PG_LARGEOBJECT | relid::PG_LARGEOBJECT_METADATA) {
            return Err(PgError::unimplemented("PLN-01", "xmin, cmin and cmax of large objects"));
        }
        for (i, row) in rows.iter_mut().enumerate() {
            let version = match by_writer {
                // The row of a sequence is written once and then changed in place, outside transactions.
                true if is_sequence => FROZEN,
                true => versions.of(row)?,
                false => FROZEN,
            };
            for attr in &self.system {
                row.push(match *attr {
                    CTID => tid::from_rowid(i as u64 + 1)?,
                    XMIN => rowver::xid(version.xmin),
                    XMAX => rowver::xid(0),
                    CMIN | CMAX => Datum::Oid(version.cid),
                    _ => Datum::Oid(self.oid),
                });
            }
        }
        Ok(())
    }
}

impl RowSource for VirtualScanSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.loaded {
            self.load(ex)?;
            self.loaded = true;
        }
        loop {
            ex.tick(&mut self.counter)?;
            let row = match self.trail.as_mut().and_then(Trail::next) {
                Some(seen) => seen,
                None => match self.buf.pop_front() {
                    Some(row) => {
                        if let Some(trail) = &mut self.trail {
                            trail.add(row.clone());
                        }
                        row
                    }
                    None => {
                        self.trail.iter_mut().for_each(Trail::end);
                        return Ok(None);
                    }
                },
            };
            if row.len() != self.width + self.system.len() {
                return Err(PgError::internal(format!(
                    "virtual relation produced a row of {} values, expected {}",
                    row.len(),
                    self.width + self.system.len()
                )));
            }
            if self.filter_applied || eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
        }
    }

    fn set_tuple_bound(&mut self, _ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.limit = bound.and_then(|n| usize::try_from(n).ok());
        Ok(())
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        if let Some(sample) = &mut self.sample {
            sample.reset();
        }
        self.loaded = false;
        self.filter_applied = false;
        self.buf.clear();
        self.trail = self.trail.take().map(|_| Trail::new());
        Ok(())
    }

    fn read_both_ways(&mut self) -> bool {
        if self.sample.is_some() {
            return false;
        }
        self.trail.get_or_insert_with(Trail::new);
        true
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(row) = self.trail.as_mut().and_then(Trail::prev) {
            ex.tick(&mut self.counter)?;
            if self.filter_applied || eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// The nodes below a bitmap scan of a catalog, which answers from the catalog's rows and not from them:
/// the number of each, and the conditions of those that search an index.
pub(super) struct BitmapCounts {
    stats: Rc<std::cell::RefCell<Vec<NodeActual>>>,
    nodes: Vec<(usize, Option<Vec<BoundExpr>>)>,
}

impl BitmapCounts {
    /// Numbers the nodes under `source` in plan order, and keeps them where statistics are collected.
    fn of(b: &mut BuildCtx, source: &PlanNode) -> Option<BitmapCounts> {
        fn number(b: &mut BuildCtx, node: &PlanNode, out: &mut Vec<(usize, Option<Vec<BoundExpr>>)>) {
            let at = b.number();
            let conditions = match &node.kind {
                NodeKind::BitmapIndexScan(n) => {
                    b.relations.push(n.index.oid);
                    Some(n.index_cond.clone())
                }
                _ => None,
            };
            out.push((at, conditions));
            node.children().into_iter().for_each(|child| number(b, child, out));
        }
        let mut nodes = Vec::new();
        number(b, source, &mut nodes);
        b.stats.clone().map(|stats| BitmapCounts { stats, nodes })
    }

    /// One search of each, for the catalog's `rows`. As in PostgreSQL, a `BitmapAnd` or `BitmapOr` counts none.
    fn add(&self, ex: &mut Executor, rows: &[Row]) -> Result<()> {
        for (at, conditions) in &self.nodes {
            let mut found = 0u32;
            if let Some(conditions) = conditions {
                for row in rows {
                    ex.check_interrupts()?;
                    found += u32::from(passes(ex, conditions, row)?);
                }
            }
            if let Some(node) = self.stats.borrow_mut().get_mut(*at) {
                node.loops += 1;
                node.rows += f64::from(found);
            }
        }
        Ok(())
    }
}

/// The rows of a system catalog that a bitmap of its indexes finds, in the order of a sequential scan.
pub(crate) fn build_catalog_bitmap_scan(node: &PlanNode, n: &pgarbor_plan::plan::BitmapHeapScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    require_virtual_select(b, &n.table)?;
    // The conditions to recheck say what the bitmap finds.
    let conditions: Vec<BoundExpr> = n.recheck.iter().chain(&n.filter).cloned().collect();
    Ok(Box::new(VirtualScanSource {
        oid: n.table.oid,
        index: None,
        width: node.width(),
        system: Vec::new(),
        bitmap: BitmapCounts::of(b, &n.source),
        sample: None,
        eq_filters: pgarbor_plan::system_index::equality_hints(&conditions),
        filter: pgarbor_plan::system_index::all_of(conditions),
        limit: None,
        filter_applied: false,
        locked: false,
        loaded: false,
        trail: None,
        buf: VecDeque::new(),
        counter: 0,
    }))
}

/// The rows of a system catalog through one of its indexes.
pub(super) fn build_catalog_index_scan(node: &PlanNode, n: &IndexScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    require_virtual_select(b, &n.table)?;
    let conditions: Vec<BoundExpr> = n.index_cond.iter().chain(&n.filter).cloned().collect();
    Ok(Box::new(VirtualScanSource {
        oid: n.table.oid,
        index: Some(crate::catalog_index::CatalogIndex::new(n)),
        width: node.width(),
        system: Vec::new(),
        bitmap: None,
        sample: None,
        eq_filters: pgarbor_plan::system_index::equality_hints(&conditions),
        filter: n.filter.clone(),
        limit: None,
        filter_applied: false,
        locked: false,
        loaded: false,
        trail: None,
        buf: VecDeque::new(),
        counter: 0,
    }))
}

pub fn build_virtual_scan(node: &PlanNode, n: &VirtualScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    if let Some(scan) = crate::toast::build_scan(n, b)? {
        return Ok(scan);
    }
    require_virtual_select(b, &n.table)?;
    Ok(Box::new(VirtualScanSource {
        oid: n.table.oid,
        index: None,
        width: node.width().saturating_sub(n.system.len()),
        system: n.system.clone(),
        bitmap: None,
        sample: n.sample.as_ref().map(|s| Sampler::new(s)),
        eq_filters: n.eq_filters.clone(),
        filter: n.filter.clone(),
        limit: None,
        filter_applied: false,
        locked: false,
        loaded: false,
        trail: None,
        buf: VecDeque::new(),
        counter: 0,
    }))
}
