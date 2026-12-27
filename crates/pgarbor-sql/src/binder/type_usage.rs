//! USAGE on the types that a stored definition names (PG `CheckUsageOnTypesInExpr`): a user who writes an
//! expression or a query into the catalog needs the right to use them.
use pgarbor_catalog::{CatalogEnv, SearchPath, StoredExpr};
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_types::cast::CastStep;
use pgarbor_types::oids;

use super::context::{Binder, ExprCtx};
use super::stored::bind_stored_expr;
use crate::deparse::query::{query_named_types, sublink_named_types};
use crate::ir::{BoundExpr, BoundQuery, ExprKind};
use crate::source::SourceMap;

/// The user type that this node names itself (PG `find_expr_references_walker`). The type of a column, a
/// function result or an operator result belongs to that object, whose dependency covers it.
pub(crate) fn named_type(node: &BoundExpr) -> Option<Oid> {
    let own = Some(node.ty.oid);
    let named = match &node.kind {
        ExprKind::Const(_) | ExprKind::Param(_) | ExprKind::CoerceToDomain(_) | ExprKind::Row(_) => own,
        ExprKind::Cast(c) => c.plan.steps.iter().rev().find_map(|step| match step {
            CastStep::DomainCheck { domain } => Some(*domain),
            CastStep::Func { .. } | CastStep::Typmod { .. } => None,
            _ => Some(c.plan.to.oid),
        }),
        // A field of a known row type is a column of that type.
        ExprKind::FieldSelect(f) if f.arg.ty.oid == oids::RECORD => own,
        _ => None,
    };
    named.filter(|oid| *oid >= FIRST_NORMAL_OID)
}

/// Requires USAGE on every type that `e` and its sub-queries name. An error shows a type as `names` sees it.
fn require_shown(env: &CatalogEnv, names: &CatalogEnv, e: &BoundExpr) -> Result<()> {
    let mut failure = None;
    e.walk(&mut |node: &BoundExpr| {
        if failure.is_some() {
            return false;
        }
        let used = named_type(node).map_or(Ok(()), |oid| env.require_type_usage(oid, names));
        let sub = || match &node.kind {
            ExprKind::SubLink(sl) => require_all(env, names, sublink_named_types(env, &sl.subquery)?),
            _ => Ok(()),
        };
        failure = used.and_then(|()| sub()).err();
        failure.is_none()
    });
    failure.map_or(Ok(()), Err)
}

fn require_all(env: &CatalogEnv, names: &CatalogEnv, types: Vec<Oid>) -> Result<()> {
    types.into_iter().try_for_each(|oid| env.require_type_usage(oid, names))
}

pub(crate) fn require(env: &CatalogEnv, e: &BoundExpr) -> Result<()> {
    require_shown(env, env, e)
}

/// [`require`] for an index, which is built with the search path `pg_catalog, pg_temp`.
/// PG `CheckUsageOnTypesInSingleRelExpr` also checks USAGE on the expression's result type.
pub(crate) fn require_for_index(env: &CatalogEnv, e: &BoundExpr) -> Result<()> {
    let safe = env.with_current_user(env.current_user(), &SearchPath::parse("pg_catalog, pg_temp")?)?;
    require_shown(env, &safe, e)?;
    if e.ty.oid >= FIRST_NORMAL_OID {
        env.require_type_usage(e.ty.oid, &safe)?;
    }
    Ok(())
}

/// [`require`] for a query; `views` are the views expanded while it was bound.
pub(crate) fn require_in_query(env: &CatalogEnv, q: &BoundQuery, views: &[Oid]) -> Result<()> {
    require_all(env, env, query_named_types(env, q, views)?)
}

/// An expression of relation `rel` that a new object copies, to check what it names.
pub(crate) fn copied(b: &Binder, e: &StoredExpr, rel: Oid) -> Result<BoundExpr> {
    let source = SourceMap::new(&e.sql);
    let mut binder = Binder::new(b.ctx, &source);
    bind_stored_expr(&mut binder, e, rel, ExprCtx::check())
}
