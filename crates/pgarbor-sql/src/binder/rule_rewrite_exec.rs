//! Per-relation rule execution loop, row-marker helpers, and RETURNING substitution.
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::attach_mod::{attach, deepen, restrict};
use super::super::context::{BindContext, Binder};
use super::super::returning::null_unless_row;
use super::super::rule_ddl::{bind_action, bind_qual, NEW_RT, OLD_RT};
use super::super::rule_walk::{walk_expr, walk_stmt};
use super::source_mod::{note_system, Source};
use super::super::target_table::DmlKind;
use super::{
    check_on_conflict, ctes_of, feature, firing, privileges_of, target_of, unsupported, Levels, Queries,
    NEW_MARK, OLD_MARK,
};
use crate::ir::{
    AccessNeeded, BoundExpr, BoundStatement, ColumnOrigin, CteBody, ExprKind, InsertSource, PseudoRelation,
    QueryBody, RangeKind, RulePrivilege, TargetEntry,
};

/// Apply the rules of the relation `levels.stmt` names. The statement against the next relation, if any,
/// replaces it in the result and is rewritten in turn (PG `rewriteTargetView` inside `RewriteQuery`).
pub(super) fn rewrite_one(
    b: &mut Binder,
    levels: Levels,
    stack: &mut Vec<(Oid, DmlKind)>,
    requires: &mut Vec<RulePrivilege>,
) -> Result<Queries> {
    let Levels { stmt, mut updated } = levels;
    let updated = (!updated.is_empty()).then(|| Levels { stmt: updated.remove(0), updated });
    let Some((target, kind)) = target_of(&stmt) else { return Ok((vec![stmt], None)) };
    let env = b.env;
    let Some(rel) = env.snapshot().relation(target.oid) else { return Ok((vec![stmt], Some(0))) };
    // The privileges of the statement as written are checked before those of what replaces it.
    let requires_at = requires.len();
    let rules = firing(rel, kind, env.replica_role());
    let updated = match updated {
        // The relation underneath decides about ON CONFLICT.
        Some(next) if rules.is_empty() => {
            let result = rewrite_one(b, next, stack, requires)?;
            if !result.0.is_empty() {
                requires.splice(requires_at..requires_at, privileges_of(&stmt));
            }
            return Ok(result);
        }
        Some(next) => Some(next),
        None => {
            check_on_conflict(&stmt, rel, env.replica_role())?;
            if rules.is_empty() {
                return Ok((vec![stmt], Some(0)));
            }
            None
        }
    };
    if stack.contains(&(rel.oid, kind)) {
        return Err(PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("infinite recursion detected in rules for relation \"{}\"", rel.name),
        ));
    }

    // The rule text is fully qualified, so it binds under an empty search path. The stored text it
    // reaches (defaults, CHECKs, views) was not necessarily written that way: a stored-text env
    // resolves each of those by its own recorded dependencies. Its relations, and their row
    // security, are the rule owner's to use.
    // The session's temporary relations are written unqualified, so they stay visible.
    let no_path = SearchPath { items: Vec::new() };
    let mut bare = env.with_current_user(rel.owner, &no_path)?;
    if let Some(temp) = env.path().temp_namespace {
        bare = bare.with_temp_namespace(temp, &no_path)?;
    }
    let bare = bare.for_stored_text("", &[]);
    let ctx = BindContext {
        env: &bare,
        session: b.ctx.session.clone(),
        io_config: b.ctx.io_config.clone(),
        statement_timestamp: b.ctx.statement_timestamp,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };

    let needs = privileges_of(&stmt);
    let mut source = Source::of(b, &stmt, rel)?;
    let unread = source.without_target(&stmt)?;
    let unconditional = rules.iter().any(|r| r.instead && r.qual.is_none());
    let mut conditions: Vec<BoundExpr> = Vec::new();
    let mut products: Vec<Levels> = Vec::new();
    // (index in `products`, the RETURNING list of each of its levels) of the rule that answers RETURNING.
    let mut returned: Option<(usize, Vec<Vec<TargetEntry>>)> = None;
    let mut instead_of_kind: Option<usize> = None;
    // Whether a rule action is an INSERT ... SELECT (PG's rule_action != sub_action), which cannot take a WITH
    // list that holds a data-modifying statement.
    let mut insert_select = false;
    for rule in &rules {
        // A temporary relation is written unqualified: the rule's dependencies say which it is.
        let _deps = bare.enter_stored("", &rule.depends_on);
        let qual = match &rule.exec_qual {
            Some(text) => {
                let mut q = bind_qual(&ctx, rel, None, text).map_err(without_position)?.bound;
                let mut system = Vec::new();
                walk_expr(&mut q, 0, &mut |e, depth| {
                    mark(e, depth);
                    note_system(e, &mut system);
                    Ok(false)
                })?;
                source.carry_system(&system)?;
                Some(q)
            }
            None => None,
        };
        // A set-operation action takes no condition, and the target is joined into it only when the
        // statement has a jointree of its own: a WHERE, FROM or USING list, or an INSERT whose rows come
        // from a query or from several VALUES rows (PG `AddQual` and `rewriteRuleAction`).
        let statement_refuses_set_op = match &stmt {
            BoundStatement::Update(u) => u.where_.is_some() || !u.from.is_empty(),
            BoundStatement::Delete(d) => d.where_.is_some() || !d.using.is_empty(),
            BoundStatement::Insert(i) => match &i.source {
                InsertSource::Values(rows) => rows.len() > 1,
                InsertSource::Query(_) => true,
                InsertSource::DefaultValues => false,
            },
            _ => false,
        };
        for text in &rule.exec_actions {
            let mut action = bind_action(&ctx, rel, text, false).map_err(without_position)?.bound;
            insert_select |= matches!(&action.stmt, BoundStatement::Insert(i) if matches!(i.source, InsertSource::Query(_)));
            let mut provides = Vec::with_capacity(action.updated.len() + 1);
            for level in std::iter::once(&mut action.stmt).chain(&mut action.updated) {
                let mut system = Vec::new();
                walk_stmt(level, 0, &mut |e, depth| {
                    mark(e, depth + 1);
                    note_system(e, &mut system);
                    Ok(false)
                })?;
                source.carry_system(&system)?;
                if matches!(level, BoundStatement::Query(q) if matches!(q.body, QueryBody::SetOp(_))) {
                    if statement_refuses_set_op || qual.is_some() {
                        return Err(feature("conditional UNION/INTERSECT/EXCEPT statements are not implemented"));
                    }
                // A utility action such as NOTIFY reads no rows (and cannot have a condition).
                } else if !matches!(level, BoundStatement::Notify { .. }) {
                    match &unread {
                        Some(unread) if !reads_rows(qual.as_ref(), level)? => {
                            attach(level, unread.source.as_ref(), [unread.where_.as_ref(), qual.as_ref()])?;
                        }
                        _ => attach(level, Some(&source), [qual.as_ref(), None])?,
                    }
                }
                provides.push(match returning_mut(level) {
                    Some(list) => std::mem::take(list),
                    None => Vec::new(),
                });
            }
            let answers = provides.first().is_some_and(|list| !list.is_empty());
            if answers && rule.instead && rule.qual.is_none() && has_returning(&stmt) {
                if returned.is_some() {
                    return Err(feature("cannot have RETURNING lists in multiple rules"));
                }
                returned = Some((products.len(), provides));
            }
            if rule.instead && target_of(&action.stmt).is_some_and(|(_, k)| k == kind) {
                instead_of_kind = Some(products.len());
            }
            products.push(action);
        }
        if rule.instead
            && let Some(q) = qual {
                conditions.push(q);
            }
    }

    if has_returning(&stmt) && returned.is_none() && rules.iter().any(|r| r.instead) {
        let (verb, event) = match kind {
            DmlKind::Update => ("UPDATE", "UPDATE"),
            DmlKind::Delete => ("DELETE", "DELETE"),
            DmlKind::Insert | DmlKind::Copy => ("INSERT", "INSERT"),
        };
        return Err(feature(format!("cannot perform {verb} RETURNING on relation \"{}\"", rel.name)).with_hint(format!(
            "You need an unconditional ON {event} DO INSTEAD rule with a RETURNING clause."
        )));
    }

    // Substitute the rule's RETURNING expressions into the statement's list.
    if let Some((i, provided)) = returned.take() {
        let action = products.get_mut(i).ok_or_else(|| PgError::internal("rule action missing"))?;
        for (level, provided) in std::iter::once(&mut action.stmt).chain(&mut action.updated).zip(&provided) {
            let list = substitute_returning(&stmt, level, provided)?;
            *returning_mut(level).ok_or_else(|| unsupported("RETURNING through this rule action"))? = list;
        }
        instead_of_kind = Some(i);
    }

    // Rewrite the actions in turn.
    // The updated statement runs before the actions of an INSERT and after those of UPDATE and DELETE.
    let keeps_original = updated.is_none();
    let mut updated_at = None;
    if let Some(updated) = updated {
        let at = if kind == DmlKind::Insert { 0 } else { products.len() };
        products.insert(at, updated);
        instead_of_kind = Some(at);
        updated_at = Some(at);
    }
    stack.push((rel.oid, kind));
    let mut rewritten: Vec<BoundStatement> = Vec::new();
    let mut tag_query: Option<usize> = None;
    let mut added = 0;
    for (i, product) in products.into_iter().enumerate() {
        let (queries, inner) = rewrite_one(b, product, stack, requires)?;
        if instead_of_kind == Some(i) {
            tag_query = inner.map(|n| rewritten.len() + n);
        }
        if updated_at != Some(i) {
            added += queries.len();
        }
        rewritten.extend(queries);
    }
    stack.pop();
    // A statement replaced by nothing at all is not checked.
    if !rewritten.is_empty() || !unconditional {
        requires.splice(requires_at..requires_at, needs);
    }
    if !ctes_of(&stmt).is_empty() {
        // Every query would need the WITH list, which must run only once.
        let kept = usize::from(keeps_original && !unconditional);
        if rewritten.len() + kept > 1 {
            return Err(feature("WITH cannot be used in a query that is rewritten by rules into multiple queries"));
        }
        // A single action carries the list along with the rows it reads. A data-modifying CTE must run
        // at the top level, whether or not the action reads those rows.
        let modifies = ctes_of(&stmt).iter().any(|c| matches!(c.body, CteBody::Modify(_)));
        if added > 0 && modifies && insert_select {
            return Err(feature("INSERT ... SELECT rule actions are not supported for queries having data-modifying statements in WITH"));
        }
        if kept > 0 && !conditions.is_empty() {
            return Err(unsupported("WITH on a statement that rules rewrite"));
        }
    }

    if unconditional || !keeps_original {
        return Ok((rewritten, tag_query));
    }
    let original = restrict(stmt, &source, conditions)?;
    Ok(if kind == DmlKind::Insert {
        rewritten.insert(0, original);
        (rewritten, Some(0))
    } else {
        rewritten.push(original);
        let last = rewritten.len() - 1;
        (rewritten, Some(last))
    })
}

fn without_position(mut e: PgError) -> PgError {
    e.position = None;
    e
}

fn has_returning(stmt: &BoundStatement) -> bool {
    match stmt {
        BoundStatement::Insert(i) => !i.returning.is_empty(),
        BoundStatement::Update(u) => !u.returning.is_empty(),
        BoundStatement::Delete(d) => !d.returning.is_empty(),
        _ => false,
    }
}

fn returning_mut(stmt: &mut BoundStatement) -> Option<&mut Vec<TargetEntry>> {
    match stmt {
        BoundStatement::Insert(i) => Some(&mut i.returning),
        BoundStatement::Update(u) => Some(&mut u.returning),
        BoundStatement::Delete(d) => Some(&mut d.returning),
        _ => None,
    }
}

/// Turn a reference to the OLD / NEW level, `depth` levels up from `e`, into a placeholder.
fn mark(e: &mut BoundExpr, depth: u32) {
    if let ExprKind::Column(c) = &mut e.kind
        && c.levels_up == depth && (c.rt_index == OLD_RT || c.rt_index == NEW_RT) {
            c.rt_index = if c.rt_index == OLD_RT { OLD_MARK } else { NEW_MARK };
        }
}

/// Whether an action or the condition of its rule reads OLD or NEW.
fn reads_rows(qual: Option<&BoundExpr>, action: &mut BoundStatement) -> Result<bool> {
    let mut found = false;
    let mut look = |e: &mut BoundExpr, _: u32| {
        found |= matches!(&e.kind, ExprKind::Column(c) if c.rt_index == OLD_MARK || c.rt_index == NEW_MARK);
        Ok(found)
    };
    if let Some(q) = qual {
        walk_expr(&mut q.clone(), 0, &mut look)?;
    }
    walk_stmt(action, 0, &mut look)?;
    Ok(found)
}

/// The statement's RETURNING list with each target column replaced by the rule's RETURNING expression.
/// A column of `old` or `new` becomes that expression read from the same row version of the action's
/// target, NULL when the action has no such row (PG `ReplaceVarsFromTargetList`, `ReturningExpr`).
fn substitute_returning(
    stmt: &BoundStatement,
    action: &mut BoundStatement,
    provided: &[TargetEntry],
) -> Result<Vec<TargetEntry>> {
    let (list, target_rt, old_rt, new_rt) = match stmt {
        BoundStatement::Insert(i) => (&i.returning, 1, i.old_rt, i.new_rt),
        BoundStatement::Update(u) => (&u.returning, u.target_rt, u.old_rt, u.new_rt),
        BoundStatement::Delete(d) => (&d.returning, d.target_rt, d.old_rt, d.new_rt),
        _ => return Err(PgError::internal("RETURNING of a non-DML statement")),
    };
    let provided: Vec<&TargetEntry> = provided.iter().filter(|t| !t.junk).collect();
    let relation = target_of(stmt).map(|(t, _)| t.oid);
    let mut out = list.clone();
    for target in &mut out {
        // A column of the statement's target stays that relation's column in the row description.
        if let (ExprKind::Column(c), Some(table)) = (&target.expr.kind, relation)
            && c.levels_up == 0 && c.rt_index == target_rt && c.attnum > 0 {
                target.origin = Some(ColumnOrigin { table, attnum: c.attnum });
            }
        walk_expr(&mut target.expr, 0, &mut |e, depth| {
            let ExprKind::Column(c) = &e.kind else { return Ok(false) };
            if c.levels_up != depth {
                return Ok(false);
            }
            let (rt, attnum) = (c.rt_index, c.attnum);
            let value = usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| provided.get(i));
            let version = match rt {
                _ if rt == target_rt => None,
                _ if rt != 0 && rt == old_rt => Some(PseudoRelation::Old),
                _ if rt != 0 && rt == new_rt => Some(PseudoRelation::New),
                _ => return Err(unsupported("this RETURNING list on a table with rules")),
            };
            let Some(v) = value else { return Err(unsupported("this RETURNING list on a table with rules")) };
            let mut expr = v.expr.clone();
            if let Some(which) = version {
                expr = row_version_of(action, expr, which)?;
            }
            *e = deepen(expr, depth)?;
            Ok(true)
        })?;
    }
    Ok(out)
}

/// `expr`, a value of the action's RETURNING list, read from its target's `old` or `new` row.
fn row_version_of(action: &mut BoundStatement, mut expr: BoundExpr, which: PseudoRelation) -> Result<BoundExpr> {
    let (range_table, target_rt, version_rt) = match action {
        BoundStatement::Insert(i) => {
            let rt = if which == PseudoRelation::Old { &mut i.old_rt } else { &mut i.new_rt };
            (&mut i.range_table, 1, rt)
        }
        BoundStatement::Update(u) => {
            let rt = if which == PseudoRelation::Old { &mut u.old_rt } else { &mut u.new_rt };
            (&mut u.range_table, u.target_rt, rt)
        }
        BoundStatement::Delete(d) => {
            let rt = if which == PseudoRelation::Old { &mut d.old_rt } else { &mut d.new_rt };
            (&mut d.range_table, d.target_rt, rt)
        }
        _ => return Err(unsupported("RETURNING through this rule action")),
    };
    if *version_rt == 0 {
        let missing = || PgError::internal("binder: rule action without a target relation");
        let mut entry = range_table.get((target_rt as usize).saturating_sub(1)).cloned().ok_or_else(missing)?;
        let RangeKind::Relation { pseudo, .. } = &mut entry.kind else { return Err(missing()) };
        *pseudo = Some(which);
        entry.alias = if which == PseudoRelation::Old { "old" } else { "new" }.to_string();
        entry.visible = false;
        entry.access = AccessNeeded::default();
        range_table.push(entry);
        *version_rt = u32::try_from(range_table.len()).map_err(|_| PgError::internal("binder: range table too long"))?;
    }
    let version_rt = *version_rt;
    walk_expr(&mut expr, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind
            && c.levels_up == depth && c.rt_index == target_rt {
                c.rt_index = version_rt;
            }
        Ok(false)
    })?;
    let is_update = matches!(action, BoundStatement::Update(_));
    let plain = matches!(&expr.kind, ExprKind::Column(c) if c.levels_up == 0 && (c.rt_index == version_rt || is_update));
    Ok(if plain { expr } else { null_unless_row(expr, version_rt) })
}
