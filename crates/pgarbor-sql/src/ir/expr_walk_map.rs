//! Child-rewriting and SQL/JSON visitor helpers for [`BoundExpr`].
//!
//! Extracted from `expr_walk.rs` to keep both modules concise.
use super::*;

impl BoundExpr {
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
