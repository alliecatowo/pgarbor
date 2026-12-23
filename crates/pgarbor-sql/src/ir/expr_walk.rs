//! Generic traversal and rewriting of [`BoundExpr`] trees. Fully implemented, frozen (v1).
//!
//! These helpers are the ONLY place that enumerates the children of every `ExprKind` variant, so
//! adding a variant breaks the build here (no `_ =>` arms) instead of silently skipping children.
//!
//! Child enumeration order is deterministic: arguments left to right; `Case` visits `arg`, then each
//! arm's `cond` then `result`, then `default`; `Aggref` visits `args`, `direct_args`, `filter`, then
//! each `order_by[i].expr`.
//!
//! **Sub-queries are opaque**: a `SubLink`'s `subquery` is NOT entered by any helper in this file
//! (its `test` expression is). Planner code that needs correlation analysis walks the subquery
//! explicitly and adjusts `levels_up` itself.
use super::expr::*;
use pgarbor_common::{Oid, Result};
use pgarbor_types::cast::{CastPlan, CastStep};
use pgarbor_types::catalog_data::{builtin_cast, builtin_proc, builtin_type, procs_named, CastMethod, Volatility};
use pgarbor_types::TypeId;

impl BoundExpr {
    /// Call `f` on every direct child expression.
    pub fn for_each_child<'a>(&'a self, f: &mut dyn FnMut(&'a BoundExpr)) {
        match &self.kind {
            ExprKind::Const(_)
            | ExprKind::Param(_)
            | ExprKind::Column(_)
            | ExprKind::InputRef(_)
            | ExprKind::OuterRef(_)
            | ExprKind::CaseTestValue
            | ExprKind::SqlValue(_)
            | ExprKind::Grouping(_)
            | ExprKind::SetToDefault { .. } => {}
            ExprKind::FuncCall(e) => e.args.iter().for_each(f),
            ExprKind::Op(e) => e.args.iter().for_each(f),
            ExprKind::Bool(e) => e.args.iter().for_each(f),
            ExprKind::NullTest(e) => f(&e.arg),
            ExprKind::BooleanTest(e) => f(&e.arg),
            ExprKind::DistinctFrom(e) => {
                f(&e.left);
                f(&e.right);
            }
            ExprKind::Case(e) => {
                if let Some(a) = &e.arg {
                    f(a);
                }
                for arm in &e.arms {
                    f(&arm.cond);
                    f(&arm.result);
                }
                if let Some(d) = &e.default {
                    f(d);
                }
            }
            ExprKind::Coalesce(args) => args.iter().for_each(f),
            ExprKind::SqlJson(e) => e.visit(f),
            ExprKind::JsonTable(e) => e.visit(f),
            ExprKind::IsJson(e) => f(&e.arg),
            ExprKind::JsonCtor(e) => e.args.iter().for_each(f),
            ExprKind::Xml(e) => e.args.iter().for_each(f),
            ExprKind::CurrentOf(args) => args.iter().for_each(f),
            ExprKind::NullIf(e) => {
                f(&e.left);
                f(&e.right);
            }
            ExprKind::MinMax(e) => e.args.iter().for_each(f),
            ExprKind::Cast(e) => f(&e.arg),
            ExprKind::CoerceToDomain(e) => f(&e.arg),
            ExprKind::Collate(e) => f(&e.arg),
            ExprKind::Array(e) => e.elements.iter().for_each(f),
            ExprKind::Row(e) => e.args.iter().for_each(f),
            ExprKind::FieldSelect(e) => f(&e.arg),
            ExprKind::Subscript(e) => {
                f(&e.array);
                for s in &e.subscripts {
                    if let Some(l) = &s.lower {
                        f(l);
                    }
                    if let Some(u) = &s.upper {
                        f(u);
                    }
                }
            }
            ExprKind::SubscriptAssign(e) => {
                f(&e.container);
                for s in &e.subscripts {
                    if let Some(l) = &s.lower {
                        f(l);
                    }
                    if let Some(u) = &s.upper {
                        f(u);
                    }
                }
                f(&e.value);
            }
            ExprKind::FieldAssign(e) => {
                f(&e.container);
                f(&e.value);
            }
            ExprKind::ScalarArrayOp(e) => {
                f(&e.left);
                f(&e.right);
            }
            ExprKind::RowCompare(e) => {
                e.left.iter().for_each(&mut *f);
                e.right.iter().for_each(&mut *f);
            }
            ExprKind::SubLink(e) => {
                if let Some(t) = &e.test {
                    f(t);
                }
            }
            ExprKind::SubPlan(e) => {
                if let Some(t) = &e.test {
                    f(t);
                }
                e.args.iter().for_each(f);
            }
            ExprKind::Aggref(e) => {
                e.args.iter().for_each(&mut *f);
                e.direct_args.iter().for_each(&mut *f);
                if let Some(fl) = &e.filter {
                    f(fl);
                }
                for o in &e.order_by {
                    f(&o.expr);
                }
            }
            ExprKind::WindowFunc(e) => {
                e.args.iter().for_each(&mut *f);
                if let Some(fl) = &e.filter {
                    f(fl);
                }
            }
        }
    }

    /// Call `f` on every direct child expression, mutably.
    pub fn for_each_child_mut(&mut self, f: &mut dyn FnMut(&mut BoundExpr)) {
        match &mut self.kind {
            ExprKind::Const(_)
            | ExprKind::Param(_)
            | ExprKind::Column(_)
            | ExprKind::InputRef(_)
            | ExprKind::OuterRef(_)
            | ExprKind::CaseTestValue
            | ExprKind::SqlValue(_)
            | ExprKind::Grouping(_)
            | ExprKind::SetToDefault { .. } => {}
            ExprKind::FuncCall(e) => e.args.iter_mut().for_each(f),
            ExprKind::Op(e) => e.args.iter_mut().for_each(f),
            ExprKind::Bool(e) => e.args.iter_mut().for_each(f),
            ExprKind::NullTest(e) => f(&mut e.arg),
            ExprKind::BooleanTest(e) => f(&mut e.arg),
            ExprKind::DistinctFrom(e) => {
                f(&mut e.left);
                f(&mut e.right);
            }
            ExprKind::Case(e) => {
                if let Some(a) = &mut e.arg {
                    f(a);
                }
                for arm in &mut e.arms {
                    f(&mut arm.cond);
                    f(&mut arm.result);
                }
                if let Some(d) = &mut e.default {
                    f(d);
                }
            }
            ExprKind::Coalesce(args) => args.iter_mut().for_each(f),
            ExprKind::SqlJson(e) => e.visit_mut(f),
            ExprKind::JsonTable(e) => e.visit_mut(f),
            ExprKind::IsJson(e) => f(&mut e.arg),
            ExprKind::JsonCtor(e) => e.args.iter_mut().for_each(f),
            ExprKind::Xml(e) => e.args.iter_mut().for_each(f),
            ExprKind::CurrentOf(args) => args.iter_mut().for_each(f),
            ExprKind::NullIf(e) => {
                f(&mut e.left);
                f(&mut e.right);
            }
            ExprKind::MinMax(e) => e.args.iter_mut().for_each(f),
            ExprKind::Cast(e) => f(&mut e.arg),
            ExprKind::CoerceToDomain(e) => f(&mut e.arg),
            ExprKind::Collate(e) => f(&mut e.arg),
            ExprKind::Array(e) => e.elements.iter_mut().for_each(f),
            ExprKind::Row(e) => e.args.iter_mut().for_each(f),
            ExprKind::FieldSelect(e) => f(&mut e.arg),
            ExprKind::Subscript(e) => {
                f(&mut e.array);
                for s in &mut e.subscripts {
                    if let Some(l) = &mut s.lower {
                        f(l);
                    }
                    if let Some(u) = &mut s.upper {
                        f(u);
                    }
                }
            }
            ExprKind::SubscriptAssign(e) => {
                f(&mut e.container);
                for s in &mut e.subscripts {
                    if let Some(l) = &mut s.lower {
                        f(l);
                    }
                    if let Some(u) = &mut s.upper {
                        f(u);
                    }
                }
                f(&mut e.value);
            }
            ExprKind::FieldAssign(e) => {
                f(&mut e.container);
                f(&mut e.value);
            }
            ExprKind::ScalarArrayOp(e) => {
                f(&mut e.left);
                f(&mut e.right);
            }
            ExprKind::RowCompare(e) => {
                e.left.iter_mut().for_each(&mut *f);
                e.right.iter_mut().for_each(&mut *f);
            }
            ExprKind::SubLink(e) => {
                if let Some(t) = &mut e.test {
                    f(t);
                }
            }
            ExprKind::SubPlan(e) => {
                if let Some(t) = &mut e.test {
                    f(t);
                }
                e.args.iter_mut().for_each(f);
            }
            ExprKind::Aggref(e) => {
                e.args.iter_mut().for_each(&mut *f);
                e.direct_args.iter_mut().for_each(&mut *f);
                if let Some(fl) = &mut e.filter {
                    f(fl);
                }
                for o in &mut e.order_by {
                    f(&mut o.expr);
                }
            }
            ExprKind::WindowFunc(e) => {
                e.args.iter_mut().for_each(&mut *f);
                if let Some(fl) = &mut e.filter {
                    f(fl);
                }
            }
        }
    }

    /// Pre-order walk of the whole tree (sub-queries opaque). `f` returns `false` to skip the
    /// children of the visited node.
    pub fn walk<'a>(&'a self, f: &mut dyn FnMut(&'a BoundExpr) -> bool) {
        if f(self) {
            self.for_each_child(&mut |c| c.walk(&mut *f));
        }
    }

    /// True when `pred` holds for this node or any descendant.
    pub fn any(&self, pred: &mut dyn FnMut(&BoundExpr) -> bool) -> bool {
        let mut found = false;
        self.walk(&mut |e| {
            if found {
                return false;
            }
            if pred(e) {
                found = true;
                return false;
            }
            true
        });
        found
    }

    /// Rebuild the node with every direct child replaced by `f(child)` (children are NOT recursed
    /// into; see [`BoundExpr::transform`]). Sub-queries are untouched.
    pub fn map_children(self, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<BoundExpr> {
        let BoundExpr { kind, ty, collation } = self;
        let kind = match kind {
            k @ (ExprKind::Const(_)
            | ExprKind::Param(_)
            | ExprKind::Column(_)
            | ExprKind::InputRef(_)
            | ExprKind::OuterRef(_)
            | ExprKind::CaseTestValue
            | ExprKind::SqlValue(_)
            | ExprKind::Grouping(_)
            | ExprKind::SetToDefault { .. }) => k,
            ExprKind::FuncCall(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::FuncCall(e)
            }
            ExprKind::Op(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::Op(e)
            }
            ExprKind::Bool(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::Bool(e)
            }
            ExprKind::NullTest(mut e) => {
                e.arg = map_one(std::mem::replace(&mut e.arg, placeholder()), f)?;
                ExprKind::NullTest(e)
            }
            ExprKind::BooleanTest(mut e) => {
                e.arg = map_one(std::mem::replace(&mut e.arg, placeholder()), f)?;
                ExprKind::BooleanTest(e)
            }
            ExprKind::DistinctFrom(mut e) => {
                e.left = map_one(std::mem::replace(&mut e.left, placeholder()), f)?;
                e.right = map_one(std::mem::replace(&mut e.right, placeholder()), f)?;
                ExprKind::DistinctFrom(e)
            }
            ExprKind::Case(mut e) => {
                if let Some(a) = e.arg.take() {
                    e.arg = Some(Box::new(f(*a)?));
                }
                let arms = std::mem::take(&mut e.arms);
                let mut out = Vec::with_capacity(arms.len());
                for arm in arms {
                    out.push(CaseArm { cond: f(arm.cond)?, result: f(arm.result)? });
                }
                e.arms = out;
                if let Some(d) = e.default.take() {
                    e.default = Some(Box::new(f(*d)?));
                }
                ExprKind::Case(e)
            }
            ExprKind::Coalesce(args) => ExprKind::Coalesce(map_vec(args, f)?),
            ExprKind::SqlJson(mut e) => {
                e.try_map(&mut |x| map_one(x, f))?;
                ExprKind::SqlJson(e)
            }
            ExprKind::JsonTable(mut e) => {
                e.try_map(&mut |x| map_one(x, f))?;
                ExprKind::JsonTable(e)
            }
            ExprKind::IsJson(mut e) => {
                e.arg = map_one(std::mem::replace(&mut e.arg, placeholder()), f)?;
                ExprKind::IsJson(e)
            }
            ExprKind::JsonCtor(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::JsonCtor(e)
            }
            ExprKind::CurrentOf(args) => ExprKind::CurrentOf(map_vec(args, f)?),
            ExprKind::Xml(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::Xml(e)
            }
            ExprKind::NullIf(mut e) => {
                e.left = map_one(std::mem::replace(&mut e.left, placeholder()), f)?;
                e.right = map_one(std::mem::replace(&mut e.right, placeholder()), f)?;
                ExprKind::NullIf(e)
            }
            ExprKind::MinMax(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::MinMax(e)
            }
            ExprKind::Cast(mut e) => {
                e.arg = map_one(std::mem::replace(&mut e.arg, placeholder()), f)?;
                ExprKind::Cast(e)
            }
            ExprKind::CoerceToDomain(mut e) => {
                e.arg = map_one(std::mem::replace(&mut e.arg, placeholder()), f)?;
                ExprKind::CoerceToDomain(e)
            }
            ExprKind::Collate(mut e) => {
                e.arg = map_one(std::mem::replace(&mut e.arg, placeholder()), f)?;
                ExprKind::Collate(e)
            }
            ExprKind::Array(mut e) => {
                e.elements = map_vec(std::mem::take(&mut e.elements), f)?;
                ExprKind::Array(e)
            }
            ExprKind::Row(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::Row(e)
            }
            ExprKind::FieldSelect(mut e) => {
                e.arg = map_one(std::mem::replace(&mut e.arg, placeholder()), f)?;
                ExprKind::FieldSelect(e)
            }
            ExprKind::Subscript(mut e) => {
                e.array = map_one(std::mem::replace(&mut e.array, placeholder()), f)?;
                let subs = std::mem::take(&mut e.subscripts);
                let mut out = Vec::with_capacity(subs.len());
                for s in subs {
                    let lower = match s.lower {
                        Some(l) => Some(f(l)?),
                        None => None,
                    };
                    let upper = match s.upper {
                        Some(u) => Some(f(u)?),
                        None => None,
                    };
                    out.push(SubscriptItem { lower, upper });
                }
                e.subscripts = out;
                ExprKind::Subscript(e)
            }
            ExprKind::SubscriptAssign(mut e) => {
                e.container = map_one(std::mem::replace(&mut e.container, placeholder()), f)?;
                let subs = std::mem::take(&mut e.subscripts);
                let mut out = Vec::with_capacity(subs.len());
                for s in subs {
                    let lower = match s.lower {
                        Some(l) => Some(f(l)?),
                        None => None,
                    };
                    let upper = match s.upper {
                        Some(u) => Some(f(u)?),
                        None => None,
                    };
                    out.push(SubscriptItem { lower, upper });
                }
                e.subscripts = out;
                e.value = map_one(std::mem::replace(&mut e.value, placeholder()), f)?;
                ExprKind::SubscriptAssign(e)
            }
            ExprKind::FieldAssign(mut e) => {
                e.container = map_one(std::mem::replace(&mut e.container, placeholder()), f)?;
                e.value = map_one(std::mem::replace(&mut e.value, placeholder()), f)?;
                ExprKind::FieldAssign(e)
            }
            ExprKind::ScalarArrayOp(mut e) => {
                e.left = map_one(std::mem::replace(&mut e.left, placeholder()), f)?;
                e.right = map_one(std::mem::replace(&mut e.right, placeholder()), f)?;
                ExprKind::ScalarArrayOp(e)
            }
            ExprKind::RowCompare(mut e) => {
                e.left = map_vec(std::mem::take(&mut e.left), f)?;
                e.right = map_vec(std::mem::take(&mut e.right), f)?;
                ExprKind::RowCompare(e)
            }
            ExprKind::SubLink(mut e) => {
                if let Some(t) = e.test.take() {
                    e.test = Some(Box::new(f(*t)?));
                }
                ExprKind::SubLink(e)
            }
            ExprKind::SubPlan(mut e) => {
                if let Some(t) = e.test.take() {
                    e.test = Some(Box::new(f(*t)?));
                }
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                ExprKind::SubPlan(e)
            }
            ExprKind::Aggref(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                e.direct_args = map_vec(std::mem::take(&mut e.direct_args), f)?;
                if let Some(fl) = e.filter.take() {
                    e.filter = Some(Box::new(f(*fl)?));
                }
                let ob = std::mem::take(&mut e.order_by);
                let mut out = Vec::with_capacity(ob.len());
                for mut o in ob {
                    o.expr = f(o.expr)?;
                    out.push(o);
                }
                e.order_by = out;
                ExprKind::Aggref(e)
            }
            ExprKind::WindowFunc(mut e) => {
                e.args = map_vec(std::mem::take(&mut e.args), f)?;
                if let Some(fl) = e.filter.take() {
                    e.filter = Some(Box::new(f(*fl)?));
                }
                ExprKind::WindowFunc(e)
            }
        };
        Ok(BoundExpr { kind, ty, collation })
    }

    /// Bottom-up rewrite: children are transformed first, then `f` is applied to the rebuilt node.
    pub fn transform(self, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<BoundExpr> {
        let collation = self.collation;
        let rebuilt = self.map_children(&mut |c| c.transform(&mut *f))?;
        Ok(f(rebuilt)?.keep_collation(collation))
    }

    /// The replacement of an expression whose result had `collation`: it stands for the same value.
    pub fn keep_collation(self, collation: Oid) -> BoundExpr {
        if self.collation == 0 { self.collated(collation) } else { self }
    }

    /// Top-down rewrite: `f` is applied first; when it returns `Ok((expr, true))` the children of
    /// the result are rewritten recursively, `(expr, false)` stops descending.
    pub fn transform_down(
        self,
        f: &mut dyn FnMut(BoundExpr) -> Result<(BoundExpr, bool)>,
    ) -> Result<BoundExpr> {
        let collation = self.collation;
        let (e, descend) = f(self)?;
        let e = e.keep_collation(collation);
        if descend {
            e.map_children(&mut |c| c.transform_down(&mut *f))
        } else {
            Ok(e)
        }
    }

    /// Contains an `Aggref` that is evaluated at this query level (`levels_up == 0`).
    pub fn contains_local_agg(&self) -> bool {
        self.any(&mut |e| matches!(&e.kind, ExprKind::Aggref(a) if a.levels_up == 0))
    }
    /// Contains any `WindowFunc`.
    pub fn contains_window(&self) -> bool {
        self.any(&mut |e| matches!(e.kind, ExprKind::WindowFunc(_)))
    }
    /// Contains a `SubLink` or `SubPlan`.
    pub fn contains_sublink(&self) -> bool {
        self.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
    }
    /// Contains a set-returning function call.
    pub fn contains_srf(&self) -> bool {
        self.any(&mut |e| matches!(&e.kind, ExprKind::FuncCall(f) if f.retset))
    }
    /// Contains a `Column` with `levels_up == 0` (a variable of the current query level).
    pub fn contains_local_column(&self) -> bool {
        self.any(&mut |e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0))
    }
    /// Contains a `Param`.
    pub fn contains_param(&self) -> bool {
        self.any(&mut |e| matches!(e.kind, ExprKind::Param(_)))
    }
    /// Worst volatility of any function/operator in the tree (`Immutable` for pure trees).
    /// SQL value functions are STABLE; sub-links are treated as VOLATILE (sub-queries are opaque); a cast
    /// is as volatile as the cast, input and output functions it calls.
    pub fn volatility(&self) -> Volatility {
        self.volatility_with(&mut |_| None)
    }
    /// Whether something in the tree itself is volatile. The queries of sub-links are not looked at: a caller that walks
    /// them asks about their expressions one by one (PG `contain_volatile_functions` goes into them).
    pub fn is_volatile_around_sublinks(&self) -> bool {
        self.volatility_of(&mut |_| None, Volatility::Immutable) == Volatility::Volatile
    }
    /// [`Self::volatility`] with `call` replacing the declared volatility of the calls it answers for.
    pub fn volatility_with(&self, call: &mut dyn FnMut(&FuncCallExpr) -> Option<Volatility>) -> Volatility {
        self.volatility_of(call, Volatility::Volatile)
    }
    fn volatility_of(&self, call: &mut dyn FnMut(&FuncCallExpr) -> Option<Volatility>, sublink: Volatility) -> Volatility {
        let mut worst = Volatility::Immutable;
        self.walk(&mut |e| {
            let v = match &e.kind {
                ExprKind::FuncCall(f) => call(f)
                    .or_else(|| text_conversion_volatility(f.func, f.args.iter()))
                    .unwrap_or(f.volatility),
                ExprKind::Op(o) => {
                    text_conversion_volatility(o.op.proc, o.args.iter()).unwrap_or(o.op.volatility)
                }
                ExprKind::Cast(c) => cast_volatility(&c.plan),
                ExprKind::DistinctFrom(d) => d.eq.volatility,
                ExprKind::NullIf(n) => n.eq.volatility,
                ExprKind::ScalarArrayOp(s) => s.op.volatility,
                ExprKind::SqlValue(_) => Volatility::Stable,
                ExprKind::SqlJson(j) => sql_json_volatility(j),
                ExprKind::SubLink(_) | ExprKind::SubPlan(_) => sublink,
                _ => Volatility::Immutable,
            };
            if v > worst {
                worst = v;
            }
            true
        });
        worst
    }
    /// All `Column` references at `levels_up == level` found in the tree (sub-queries opaque).
    pub fn collect_columns(&self, level: u32, out: &mut Vec<ColumnRef>) {
        self.walk(&mut |e| {
            if let ExprKind::Column(c) = &e.kind {
                if c.levels_up == level {
                    out.push(*c);
                }
            }
            true
        });
    }
}

/// A path that compares datetimes across time zones makes its SQL/JSON function STABLE.
fn sql_json_volatility(e: &SqlJsonExpr) -> Volatility {
    let mut path = &e.path;
    while let ExprKind::Cast(c) = &path.kind {
        path = &c.arg;
    }
    let Some(pgarbor_types::Datum::Text(text)) = path.as_const() else { return Volatility::Immutable };
    let vars: Vec<(&str, u32)> = e.passing.iter().map(|(n, v)| (n.as_str(), v.ty.oid)).collect();
    match pgarbor_types::jsonpath::parse(text) {
        Ok(path) if pgarbor_types::jsonpath::is_mutable(&path, &vars) => Volatility::Stable,
        _ => Volatility::Immutable,
    }
}

/// Volatility of the built-in SQL-language functions whose body only converts an argument to `text` and
/// passes it to an immutable function (`text || anynonarray`, `quote_literal(anyelement)`, ...). They are
/// declared STABLE, but PG inlines the body first, so what counts is the output function of each
/// argument's type: `1 || 'x'` is immutable, `now() || 'x'` is not. `None` for every other function.
fn text_conversion_volatility<'e>(proc: Oid, args: impl Iterator<Item = &'e BoundExpr>) -> Option<Volatility> {
    const QUOTE_LITERAL: Oid = 1285;
    const QUOTE_NULLABLE: Oid = 1290;
    const TEXTANYCAT: Oid = 2003;
    const ANYTEXTCAT: Oid = 2004;
    if !matches!(proc, QUOTE_LITERAL | QUOTE_NULLABLE | TEXTANYCAT | ANYTEXTCAT) {
        return None;
    }
    Some(args.map(|a| to_text_volatility(a.ty.oid)).max().unwrap_or(Volatility::Immutable))
}

/// Volatility of `x::text` for a value of type `ty`.
fn to_text_volatility(ty: Oid) -> Volatility {
    match builtin_cast(ty, TypeId::TEXT.oid) {
        Some(c) if c.method == CastMethod::Binary => Volatility::Immutable,
        Some(c) if c.method == CastMethod::Function => builtin_proc(c.func).map_or(Volatility::Stable, |p| p.volatility),
        _ if ty == TypeId::TEXT.oid => Volatility::Immutable,
        _ => io_volatility(ty, false),
    }
}

/// Worst volatility of the functions a cast calls.
fn cast_volatility(plan: &CastPlan) -> Volatility {
    plan.steps
        .iter()
        .map(|step| match step {
            CastStep::Func { proc, volatility, .. } => builtin_proc(*proc).map_or(*volatility, |p| p.volatility),
            CastStep::ViaIo { from, to } => io_volatility(from.oid, false).max(io_volatility(to.oid, true)),
            CastStep::ArrayCoerce { elem_plan } => cast_volatility(elem_plan),
            CastStep::Relabel | CastStep::RecordCoerce { .. } | CastStep::Typmod { .. } | CastStep::DomainCheck { .. } => {
                Volatility::Immutable
            }
        })
        .max()
        .unwrap_or(Volatility::Immutable)
}

/// Volatility of a type's input or output function. Types made by users (enums, domains, ranges,
/// composites and their arrays) all convert through STABLE functions.
fn io_volatility(ty: Oid, input: bool) -> Volatility {
    let Some(t) = builtin_type(ty) else { return Volatility::Stable };
    let name = if input { t.input } else { t.output };
    procs_named(name).map(|p| p.volatility).max().unwrap_or(Volatility::Stable)
}

/// Child visitors of the SQL/JSON nodes; `$($m:tt)?` selects shared or mutable access.
macro_rules! json_children {
    ($visit_sql:ident, $visit_level:ident, $($m:tt)?) => {
        impl SqlJsonExpr {
            pub fn $visit_sql<'a>(&'a $($m)? self, f: &mut dyn FnMut(&'a $($m)? BoundExpr)) {
                f(& $($m)? self.context);
                f(& $($m)? self.path);
                for (_, e) in & $($m)? self.passing {
                    f(e);
                }
                if let Some(c) = & $($m)? self.coercion {
                    f(c);
                }
                for b in [& $($m)? self.on_empty, & $($m)? self.on_error] {
                    if let Some(JsonBehavior::Default(e)) = b {
                        f(e);
                    }
                }
            }
        }

        fn $visit_level<'a>(level: &'a $($m)? JsonTableLevel, f: &mut dyn FnMut(&'a $($m)? BoundExpr)) {
            for c in & $($m)? level.columns {
                match c {
                    JsonTableColumn::Ordinality { .. } => {}
                    JsonTableColumn::Value { expr, .. } => expr.$visit_sql(f),
                    JsonTableColumn::Nested(n) => $visit_level(n, f),
                }
            }
        }

        impl JsonTableExpr {
            pub fn $visit_sql<'a>(&'a $($m)? self, f: &mut dyn FnMut(&'a $($m)? BoundExpr)) {
                f(& $($m)? self.context);
                for (_, e) in & $($m)? self.passing {
                    f(e);
                }
                $visit_level(& $($m)? self.root, f);
            }
        }
    };
}

json_children!(visit, visit_level,);
json_children!(visit_mut, visit_level_mut, mut);

/// Replace every child with `f(child)`, stopping at the first error.
macro_rules! json_try_map {
    ($t:ty) => {
        impl $t {
            fn try_map(&mut self, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
                let mut failed = None;
                self.visit_mut(&mut |e| {
                    if failed.is_none() {
                        match f(std::mem::replace(e, placeholder())) {
                            Ok(new) => *e = new,
                            Err(err) => failed = Some(err),
                        }
                    }
                });
                failed.map_or(Ok(()), Err)
            }
        }
    };
}

json_try_map!(SqlJsonExpr);
json_try_map!(JsonTableExpr);

fn placeholder() -> BoundExpr {
    BoundExpr::bool_const(false)
}

fn map_one(e: BoundExpr, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<BoundExpr> {
    f(e)
}

fn map_vec(v: Vec<BoundExpr>, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<Vec<BoundExpr>> {
    let mut out = Vec::with_capacity(v.len());
    for e in v {
        out.push(f(e)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_types::Datum;

    fn int(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    #[test]
    fn walk_and_transform() {
        let e = BoundExpr::and_all(vec![BoundExpr::bool_const(true), BoundExpr::not(BoundExpr::bool_const(false))]);
        let mut n = 0;
        e.walk(&mut |_| {
            n += 1;
            true
        });
        assert_eq!(n, 4);
        let t = e
            .transform(&mut |x| Ok(if x.is_true_const() { int(1) } else { x }))
            .unwrap();
        assert!(t.any(&mut |x| x.as_const() == Some(&Datum::Int4(1))));
    }

    #[test]
    fn volatility_pure() {
        assert_eq!(int(1).volatility(), Volatility::Immutable);
    }
}
