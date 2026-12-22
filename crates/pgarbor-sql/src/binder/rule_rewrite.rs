//! Query rewriting by the rules of a data-modifying statement's target (PG `rewriteHandler.c`
//! `RewriteQuery` and `rewriteManip.c`).
//!
//! PG merges the statement's range table into every action. Here the statement becomes a derived table
//! with one row per affected row, holding the OLD columns followed by the NEW columns; each action
//! joins it and reads OLD and NEW from it.
use pgarbor_catalog::model::{acl_mode, RelKind, Relation, Rule, TriggerEvent, TriggerTiming};
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::context::{BindContext, Binder};
use super::view_dml::ViewInfo;
use super::rule_ddl::{bind_action, bind_qual, NEW_RT, OLD_RT};
use super::rule_walk::{walk_expr, walk_stmt};
use super::target_table::DmlKind;
use crate::ir::{
    AccessNeeded, BoolExpr, BoolOp, BoolTestKind, BooleanTest, BoundExpr, BoundInsert, BoundMerge, BoundQuery,
    BoundRewritten, BoundSelect, BoundStatement, BoundValues, ColumnOrigin, ExprKind, FromItem, InsertSource,
    MergeActionKind, OutputColumn, Overriding, QueryBody, RangeColumn, RangeEntry, RangeKind, RulePrivilege,
    TargetEntry, TargetTable,
};

/// Placeholders for the OLD / NEW level while a condition or action is restructured.
const OLD_MARK: u32 = u32::MAX - 1;
const NEW_MARK: u32 = u32::MAX;

fn unsupported(what: &str) -> PgError {
    PgError::unimplemented("SQL-28", what)
}

fn feature(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)
}

fn event_code(kind: DmlKind) -> u8 {
    match kind {
        DmlKind::Update => b'2',
        DmlKind::Insert | DmlKind::Copy => b'3',
        DmlKind::Delete => b'4',
    }
}

/// The rules that fire for `kind` on `rel`, in name order.
fn firing(rel: &Relation, kind: DmlKind) -> Vec<Rule> {
    let code = event_code(kind);
    let mut rules: Vec<Rule> =
        rel.rules.iter().filter(|r| r.event == code && matches!(r.enabled, b'O' | b'A')).cloned().collect();
    rules.sort_by(|a, b| a.name.cmp(&b.name));
    rules
}

/// Whether `rel` (a view) takes `kind` statements through its rules instead of automatic updating.
pub fn has_instead_rule(rel: &Relation, kind: DmlKind) -> bool {
    firing(rel, kind).iter().any(|r| r.instead && r.qual.is_none())
}

/// Whether `rel` (a view) has a conditional INSTEAD rule for `kind` and no unconditional one. PG
/// never rewrites such a statement automatically, so it is refused rather than run on the base table.
pub fn has_conditional_instead_rule(rel: &Relation, kind: DmlKind) -> bool {
    let rules = firing(rel, kind);
    rules.iter().any(|r| r.instead && r.qual.is_some()) && !rules.iter().any(|r| r.instead && r.qual.is_none())
}

/// Whether a `kind` statement on view `rel` is bound against the view itself.
pub(super) fn takes_view_as_written(b: &Binder, rel: &Relation, kind: DmlKind) -> bool {
    b.plain_view == Some(rel.oid)
        || has_instead_rule(rel, kind)
        || (kind == DmlKind::Insert && has_instead_of_trigger(b, rel.oid, kind))
}

/// Whether `view` has a row-level INSTEAD OF trigger for this kind of change.
pub(super) fn has_instead_of_trigger(b: &Binder, view: Oid, kind: DmlKind) -> bool {
    let event = match kind {
        DmlKind::Insert | DmlKind::Copy => TriggerEvent::Insert,
        DmlKind::Update => TriggerEvent::Update,
        DmlKind::Delete => TriggerEvent::Delete,
    };
    b.env
        .snapshot()
        .triggers_of(view)
        .any(|t| t.timing == TriggerTiming::InsteadOf && t.events.contains(&event))
}

/// The executor fires INSTEAD OF triggers only for an INSERT that names their view.
pub(super) fn unsupported_instead_of() -> PgError {
    PgError::unimplemented("SQL-04", "INSTEAD OF triggers for UPDATE, DELETE, MERGE or through an outer view")
}

/// Called before a `kind` statement on `view` is retargeted at its base table. A conditional
/// INSTEAD rule makes the view not updatable; `DO ALSO` rules are remembered for [`rewrite_also`].
pub(super) fn check_auto_update(b: &mut Binder, view: &Relation, info: &ViewInfo, kind: DmlKind) -> Result<()> {
    // The views underneath are skipped by the retargeting, so their rules cannot fire.
    let env = b.env;
    let ruled = |oid: Oid| env.snapshot().relation(oid).is_some_and(|r| !firing(r, kind).is_empty());
    if info.levels.iter().skip(1).any(|l| ruled(l.view_oid)) {
        return Err(unsupported("rules on a view underneath an automatically updatable view"));
    }
    if info.levels.iter().any(|l| has_instead_of_trigger(b, l.view_oid, kind)) {
        return Err(unsupported_instead_of());
    }
    let rules = firing(view, kind);
    if rules.iter().any(|r| r.instead) {
        return Err(super::view_dml::conditional_rule_error(kind, &view.name));
    }
    if !rules.is_empty() {
        b.also_view = Some(view.oid);
    }
    Ok(())
}

fn target_of(stmt: &BoundStatement) -> Option<(&TargetTable, DmlKind)> {
    match stmt {
        BoundStatement::Insert(i) => Some((&i.target, DmlKind::Insert)),
        BoundStatement::Update(u) => Some((&u.target, DmlKind::Update)),
        BoundStatement::Delete(d) => Some((&d.target, DmlKind::Delete)),
        _ => None,
    }
}

pub(super) fn is_dml(stmt: &BoundStatement) -> bool {
    target_of(stmt).is_some()
}

/// Reject a data-modifying statement that rules would rewrite where rewriting is not available.
pub fn check_nested(b: &mut Binder, stmt: &BoundStatement, in_with: bool) -> Result<()> {
    let also_view = b.also_view.take();
    let Some((target, kind)) = target_of(stmt) else { return Ok(()) };
    // A retargeted view statement is subject to the view's rules, not only the base table's.
    let Some(rel) = b.env.snapshot().relation(also_view.unwrap_or(target.oid)) else { return Ok(()) };
    check_on_conflict(&stmt, rel)?;
    let rules = firing(rel, kind);
    if rules.is_empty() {
        return Ok(());
    }
    if !in_with {
        return Err(unsupported("EXPLAIN of a statement that rules rewrite"));
    }
    Err(feature(if rules.iter().any(|r| r.instead && r.actions.is_empty() && r.qual.is_none()) {
        "DO INSTEAD NOTHING rules are not supported for data-modifying statements in WITH"
    } else if rules.iter().any(|r| r.instead && r.qual.is_some()) {
        "conditional DO INSTEAD rules are not supported for data-modifying statements in WITH"
    } else if rules.iter().any(|r| !r.instead) {
        "DO ALSO rules are not supported for data-modifying statements in WITH"
    } else if rules.iter().map(|r| r.actions.len()).sum::<usize>() > 1 {
        "multi-statement DO INSTEAD rules are not supported for data-modifying statements in WITH"
    } else {
        return Err(unsupported("a data-modifying statement in WITH on a table with rules"));
    }))
}

/// Rewrite a top-level statement; statements no rule applies to are returned unchanged.
pub fn rewrite(b: &mut Binder, stmt: BoundStatement) -> Result<BoundStatement> {
    if let BoundStatement::Merge(m) = &stmt {
        reject_merge(b, m)?;
        return Ok(stmt);
    }
    let Some((target, kind)) = target_of(&stmt) else { return Ok(stmt) };
    let Some(rel) = b.env.snapshot().relation(target.oid) else { return Ok(stmt) };
    check_on_conflict(&stmt, rel)?;
    if firing(rel, kind).is_empty() {
        return Ok(stmt);
    }
    let default_tag = match kind {
        DmlKind::Update => "UPDATE 0",
        DmlKind::Delete => "DELETE 0",
        DmlKind::Insert | DmlKind::Copy => "INSERT 0 0",
    };
    let mut stack = Vec::new();
    let mut requires = Vec::new();
    let (queries, tag_query) = rewrite_one(b, stmt, None, &mut stack, &mut requires)?;
    Ok(BoundStatement::Rewritten(Box::new(BoundRewritten { queries, tag_query, default_tag, requires })))
}

/// Rewrite a view statement that has `DO ALSO` rules: `viewed` is the statement bound against the view
/// and `updated` the same statement retargeted at the base table.
pub fn rewrite_also(b: &mut Binder, viewed: BoundStatement, updated: BoundStatement) -> Result<BoundStatement> {
    let default_tag = match target_of(&updated) {
        Some((_, DmlKind::Update)) => "UPDATE 0",
        Some((_, DmlKind::Delete)) => "DELETE 0",
        _ => "INSERT 0 0",
    };
    let mut stack = Vec::new();
    let mut requires = Vec::new();
    let (queries, tag_query) = rewrite_one(b, viewed, Some(updated), &mut stack, &mut requires)?;
    Ok(BoundStatement::Rewritten(Box::new(BoundRewritten { queries, tag_query, default_tag, requires })))
}

/// PG refuses a MERGE action whose kind a rule applies to.
pub(super) fn reject_merge(b: &Binder, merge: &BoundMerge) -> Result<()> {
    let Some(rel) = b.env.snapshot().relation(merge.target.oid) else { return Ok(()) };
    let ruled = merge.whens.iter().any(|w| {
        let kind = match w.action {
            MergeActionKind::Update { .. } => DmlKind::Update,
            MergeActionKind::Delete => DmlKind::Delete,
            MergeActionKind::Insert { .. } => DmlKind::Insert,
            MergeActionKind::DoNothing => return false,
        };
        !firing(rel, kind).is_empty()
    });
    if ruled {
        return Err(feature(format!("cannot execute MERGE on relation \"{}\"", rel.name))
            .with_detail("MERGE is not supported for relations with rules."));
    }
    Ok(())
}

type Queries = (Vec<BoundStatement>, Option<usize>);

/// Rewrite the DML of `COPY (query) TO`. COPY runs exactly one query (PG `BeginCopyTo`), so rules that
/// leave none, add to it or depend on a condition are rejected.
pub(super) fn rewrite_copy_query(b: &mut Binder, stmt: BoundStatement) -> Result<BoundStatement> {
    let rules = target_of(&stmt)
        .and_then(|(target, kind)| b.env.snapshot().relation(target.oid).map(|rel| firing(rel, kind)))
        .unwrap_or_default();
    let BoundStatement::Rewritten(rewritten) = rewrite(b, stmt.clone())? else { return Ok(stmt) };
    let mut queries = rewritten.queries;
    match (queries.pop(), queries.is_empty()) {
        (Some(query), true) => Ok(query),
        (None, _) => Err(feature("DO INSTEAD NOTHING rules are not supported for COPY")),
        (Some(_), false) => Err(feature(
            match rules.iter().find(|r| !r.instead || r.qual.is_some()) {
                Some(rule) if rule.instead => "conditional DO INSTEAD rules are not supported for COPY",
                Some(_) => "DO ALSO rules are not supported for COPY",
                None => "multi-statement DO INSTEAD rules are not supported for COPY",
            },
        )),
    }
}

/// What `stmt` itself needs on its target, whatever its rules replace it with. PG keeps the original
/// range table in every query it produces, so these checks stay with the invoking role.
fn privileges_of(stmt: &BoundStatement) -> Result<Vec<RulePrivilege>> {
    let Some((target, _)) = target_of(stmt) else { return Ok(Vec::new()) };
    let need = |mode, columns| RulePrivilege { table: target.oid, mode, columns, check_as: target.check_as };
    Ok(match stmt {
        BoundStatement::Insert(i) => {
            let mut needs = vec![need(acl_mode::INSERT, i.columns.clone())];
            // UPDATE and DELETE read the target to find their rows; INSERT only through RETURNING.
            let mut read: Vec<i16> = Vec::new();
            for t in &i.returning {
                walk_expr(&mut t.expr.clone(), 0, &mut |e, depth| {
                    if let ExprKind::Column(c) = &e.kind {
                        if c.levels_up == depth {
                            read.push(c.attnum);
                        }
                    }
                    Ok(false)
                })?;
            }
            if !read.is_empty() {
                // A whole-row or system column takes the table-level privilege.
                if read.iter().any(|a| *a <= 0) {
                    read.clear();
                }
                needs.push(need(acl_mode::SELECT, read));
            }
            needs
        }
        BoundStatement::Update(u) => {
            let assigned = u.assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
            vec![need(acl_mode::UPDATE, assigned)]
        }
        BoundStatement::Delete(_) => vec![need(acl_mode::DELETE, Vec::new())],
        _ => Vec::new(),
    })
}

/// ON CONFLICT cannot be combined with an `INSERT` rule that produces a statement, nor with any `UPDATE`
/// rule (the conflict action would bypass it), whether or not an `INSERT` rule exists.
fn check_on_conflict(stmt: &BoundStatement, rel: &Relation) -> Result<()> {
    let BoundStatement::Insert(insert) = stmt else { return Ok(()) };
    if insert.on_conflict.is_some()
        && (firing(rel, DmlKind::Insert).iter().any(|r| !r.actions.is_empty()) || !firing(rel, DmlKind::Update).is_empty())
    {
        return Err(feature("INSERT with ON CONFLICT clause cannot be used with table that has INSERT or UPDATE rules"));
    }
    Ok(())
}

/// `updated` is set when `stmt` targets an automatically updatable view: it replaces `stmt` in the result
/// and is rewritten in turn by the base table's rules.
fn rewrite_one(
    b: &mut Binder,
    stmt: BoundStatement,
    updated: Option<BoundStatement>,
    stack: &mut Vec<(Oid, DmlKind)>,
    requires: &mut Vec<RulePrivilege>,
) -> Result<Queries> {
    let Some((target, kind)) = target_of(&stmt) else { return Ok((vec![stmt], None)) };
    let env = b.env;
    let Some(rel) = env.snapshot().relation(target.oid) else { return Ok((vec![stmt], Some(0))) };
    check_on_conflict(&stmt, rel)?;
    let rules = firing(rel, kind);
    if rules.is_empty() {
        return Ok((vec![stmt], Some(0)));
    }
    if stack.contains(&(rel.oid, kind)) {
        return Err(PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("infinite recursion detected in rules for relation \"{}\"", rel.name),
        ));
    }
    match &stmt {
        BoundStatement::Insert(i) => {
            if !i.ctes.is_empty() {
                return Err(unsupported("WITH on a statement that rules rewrite"));
            }
        }
        BoundStatement::Update(u) if !u.ctes.is_empty() => return Err(unsupported("WITH on a statement that rules rewrite")),
        BoundStatement::Delete(d) if !d.ctes.is_empty() => return Err(unsupported("WITH on a statement that rules rewrite")),
        _ => {}
    }

    // The rule text is fully qualified, so it binds under an empty search path. The stored text it
    // reaches (defaults, CHECKs, views) was not necessarily written that way: a stored-text env
    // resolves each of those by its own recorded dependencies. Its relations, and their row
    // security, are the rule owner's to use.
    let bare = env.with_current_user(rel.owner, &SearchPath { items: Vec::new() })?.for_stored_text("", &[]);
    let ctx = BindContext {
        env: &bare,
        session: b.ctx.session.clone(),
        io_config: b.ctx.io_config.clone(),
        statement_timestamp: b.ctx.statement_timestamp,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };

    let needs = privileges_of(&stmt)?;
    let source = Source::of(b, &stmt, rel)?;
    let unconditional = rules.iter().any(|r| r.instead && r.qual.is_none());
    let mut conditions: Vec<BoundExpr> = Vec::new();
    let mut products: Vec<BoundStatement> = Vec::new();
    // (index in `products`, the action's RETURNING list) of the rule that answers RETURNING.
    let mut returned: Option<(usize, Vec<TargetEntry>)> = None;
    let mut instead_of_kind: Option<usize> = None;
    for rule in &rules {
        let qual = match &rule.exec_qual {
            Some(text) => {
                let mut q = bind_qual(&ctx, rel, None, text).map_err(without_position)?.bound;
                walk_expr(&mut q, 0, &mut |e, depth| Ok(mark(e, depth)))?;
                Some(q)
            }
            None => None,
        };
        for text in &rule.exec_actions {
            let mut action = bind_action(&ctx, rel, text).map_err(without_position)?.bound;
            walk_stmt(&mut action, 0, &mut |e, depth| Ok(mark(e, depth + 1)))?;
            attach(&mut action, &source, qual.as_ref())?;
            let provides = match &mut action {
                BoundStatement::Insert(i) => std::mem::take(&mut i.returning),
                BoundStatement::Update(u) => std::mem::take(&mut u.returning),
                BoundStatement::Delete(d) => std::mem::take(&mut d.returning),
                _ => Vec::new(),
            };
            if !provides.is_empty() && rule.instead && rule.qual.is_none() && has_returning(&stmt) {
                if returned.is_some() {
                    return Err(feature("cannot have RETURNING lists in multiple rules"));
                }
                returned = Some((products.len(), provides));
            }
            if rule.instead && target_of(&action).is_some_and(|(_, k)| k == kind) {
                instead_of_kind = Some(products.len());
            }
            products.push(action);
        }
        if rule.instead {
            if let Some(q) = qual {
                conditions.push(q);
            }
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
        let list = substitute_returning(&stmt, &provided)?;
        match products.get_mut(i) {
            Some(BoundStatement::Insert(x)) => x.returning = list,
            Some(BoundStatement::Update(x)) => x.returning = list,
            Some(BoundStatement::Delete(x)) => x.returning = list,
            _ => return Err(unsupported("RETURNING through this rule action")),
        }
        instead_of_kind = Some(i);
    }

    // Rewrite the actions in turn.
    // The updated statement runs before the actions of an INSERT and after those of UPDATE and DELETE.
    let keeps_original = updated.is_none();
    if let Some(updated) = updated {
        let at = if kind == DmlKind::Insert { 0 } else { products.len() };
        products.insert(at, updated);
        instead_of_kind = Some(at);
    }
    stack.push((rel.oid, kind));
    let mut rewritten: Vec<BoundStatement> = Vec::new();
    let mut tag_query: Option<usize> = None;
    for (i, product) in products.into_iter().enumerate() {
        let (queries, inner) = rewrite_one(b, product, None, stack, requires)?;
        if instead_of_kind == Some(i) {
            tag_query = inner.map(|n| rewritten.len() + n);
        }
        rewritten.extend(queries);
    }
    stack.pop();
    // A statement replaced by nothing at all is not checked.
    if !rewritten.is_empty() || !unconditional {
        requires.extend(needs);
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

/// Turn a reference to the OLD / NEW level, `depth` levels up from `e`, into a placeholder.
fn mark(e: &mut BoundExpr, depth: u32) -> bool {
    if let ExprKind::Column(c) = &mut e.kind {
        if c.levels_up == depth && (c.rt_index == OLD_RT || c.rt_index == NEW_RT) {
            c.rt_index = if c.rt_index == OLD_RT { OLD_MARK } else { NEW_MARK };
        }
    }
    false
}

/// The affected rows of the statement being rewritten.
struct Source {
    entry: RangeEntry,
    /// Attribute slots of the target; NEW column `a` is source column `width + a`.
    width: i16,
}

impl Source {
    /// Point every placeholder below `stmt` at range entry `rt` of the level `home` levels deep.
    fn resolve(&self, stmt: &mut BoundStatement, rt: u32, home: u32) -> Result<()> {
        walk_stmt(stmt, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.rt_index == OLD_MARK || c.rt_index == NEW_MARK {
                    if c.attnum <= 0 {
                        return Err(unsupported("a whole-row or system column reference to OLD or NEW"));
                    }
                    if depth < home {
                        return Err(unsupported("OLD or NEW in this part of a rule action"));
                    }
                    if c.rt_index == NEW_MARK {
                        c.attnum += self.width;
                    }
                    c.rt_index = rt;
                    c.levels_up = depth - home;
                }
            }
            Ok(false)
        })
    }

    fn of(b: &mut Binder, stmt: &BoundStatement, rel: &Relation) -> Result<Source> {
        let width = i16::try_from(rel.columns.len()).map_err(|_| unsupported("this many columns"))?;
        let nulls = |prefix: &str| -> Vec<TargetEntry> {
            rel.columns.iter().map(|c| output(BoundExpr::null(c.type_id), format!("{prefix}.{}", c.name))).collect()
        };
        let mut sel = BoundSelect::empty();
        match stmt {
            BoundStatement::Insert(ins) => {
                sel.target_list = nulls("old");
                insert_rows(ins, &mut sel)?;
            }
            BoundStatement::Update(upd) => {
                sel.range_table = dml_range_table(b, &upd.range_table, upd.target_rt, rel)?;
                sel.from = std::iter::once(FromItem::Range(upd.target_rt)).chain(upd.from.clone()).collect();
                sel.where_ = upd.where_.clone();
                sel.target_list = old_columns(rel, upd.target_rt);
                for c in &rel.columns {
                    let assigned = upd
                        .assignments
                        .iter()
                        .find_map(|a| a.targets.iter().any(|t| t.attnum == c.attnum).then_some(a));
                    let expr = match assigned {
                        Some(a) if a.targets.len() > 1 => {
                            return Err(unsupported("a multiple-column assignment on a table with rules"))
                        }
                        Some(a) => match a.value.kind {
                            ExprKind::SetToDefault { .. } => column_default(&upd.target, c.attnum, c.type_id),
                            _ => a.value.clone(),
                        },
                        None if c.dropped => BoundExpr::null(c.type_id),
                        None => BoundExpr::column(0, upd.target_rt, c.attnum, c.type_id),
                    };
                    sel.target_list.push(output(expr, format!("new.{}", c.name)));
                }
            }
            BoundStatement::Delete(del) => {
                sel.range_table = dml_range_table(b, &del.range_table, del.target_rt, rel)?;
                sel.from = std::iter::once(FromItem::Range(del.target_rt)).chain(del.using.clone()).collect();
                sel.where_ = del.where_.clone();
                sel.target_list = old_columns(rel, del.target_rt);
                sel.target_list.extend(nulls("new"));
            }
            _ => return Err(PgError::internal("rule source of a non-DML statement")),
        }
        sel.has_sublinks = true;
        let output: Vec<OutputColumn> = sel
            .target_list
            .iter()
            .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: None })
            .collect();
        let columns = output.iter().map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false }).collect();
        let entry = RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(query_of(QueryBody::Select(Box::new(sel)), output)) },
            alias: "*rule_rows*".to_string(),
            columns,
            lateral: false,
            visible: false,
            access: AccessNeeded::default(),
        };
        Ok(Source { entry, width })
    }
}

fn query_of(body: QueryBody, output: Vec<OutputColumn>) -> BoundQuery {
    BoundQuery {
        ctes: Vec::new(),
        body,
        output,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        locking: Vec::new(),
    }
}

fn output(expr: BoundExpr, name: String) -> TargetEntry {
    TargetEntry { expr, name, junk: false, origin: None }
}

fn old_columns(rel: &Relation, rt: u32) -> Vec<TargetEntry> {
    rel.columns
        .iter()
        .map(|c| {
            let expr = if c.dropped {
                BoundExpr::null(c.type_id)
            } else {
                BoundExpr::column(0, rt, c.attnum, c.type_id)
            };
            output(expr, format!("old.{}", c.name))
        })
        .collect()
}

/// The range table of an UPDATE / DELETE as a query reads it: a view target is expanded.
fn dml_range_table(b: &mut Binder, rt: &[RangeEntry], target_rt: u32, rel: &Relation) -> Result<Vec<RangeEntry>> {
    let mut range_table = rt.to_vec();
    let entry = (target_rt as usize)
        .checked_sub(1)
        .and_then(|i| range_table.get_mut(i))
        .ok_or_else(|| PgError::internal("DML target range entry missing"))?;
    entry.access.select = true;
    entry.access.update = false;
    entry.access.delete = false;
    if rel.kind == RelKind::View {
        let outer = std::mem::replace(&mut b.check_as, entry.access.check_as);
        let query = super::view_dml::bind_view_query(b, rel);
        b.check_as = outer;
        let query = query?;
        entry.kind = RangeKind::Subquery { query: Box::new(query) };
    }
    Ok(range_table)
}

fn column_default(target: &TargetTable, attnum: i16, ty: pgarbor_types::TypeId) -> BoundExpr {
    target.column(attnum).and_then(|c| c.default.clone()).unwrap_or_else(|| BoundExpr::null(ty))
}

/// Make `sel` produce the NEW columns of the rows an INSERT proposes, after the columns it already has.
fn insert_rows(ins: &BoundInsert, sel: &mut BoundSelect) -> Result<()> {
    let target = &ins.target;
    let position = |attnum: i16| ins.columns.iter().position(|a| *a == attnum);
    // One VALUES row is read in place; several rows and queries become a derived table.
    let inner: Option<BoundQuery> = match &ins.source {
        InsertSource::DefaultValues => None,
        InsertSource::Values(rows) if rows.len() == 1 => None,
        InsertSource::Values(rows) => {
            let types: Vec<pgarbor_types::TypeId> = ins
                .columns
                .iter()
                .map(|a| target.column(*a).map(|c| c.ty).ok_or_else(|| PgError::internal("INSERT column out of range")))
                .collect::<Result<_>>()?;
            let rows: Vec<Vec<BoundExpr>> = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .zip(&ins.columns)
                        .zip(&types)
                        .map(|((e, a), ty)| match e.kind {
                            ExprKind::SetToDefault { .. } => column_default(target, *a, *ty),
                            _ => e.clone(),
                        })
                        .collect()
                })
                .collect();
            let output = types.iter().map(|t| OutputColumn { name: "column".into(), ty: *t, origin: None }).collect();
            Some(query_of(QueryBody::Values(BoundValues { types, rows }), output))
        }
        InsertSource::Query(q) => Some((**q).clone()),
    };
    if let Some(query) = inner {
        let columns = query
            .output
            .iter()
            .map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false })
            .collect();
        sel.range_table.push(RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(query) },
            alias: "*rule_values*".to_string(),
            columns,
            lateral: false,
            visible: false,
            access: AccessNeeded::default(),
        });
        sel.from.push(FromItem::Range(1));
    }
    let derived = !sel.from.is_empty();
    for c in &target.columns {
        let expr = match position(c.attnum) {
            Some(i) if derived => {
                let n = i16::try_from(i + 1).map_err(|_| unsupported("this many columns"))?;
                BoundExpr::column(0, 1, n, c.ty)
            }
            Some(i) => match &ins.source {
                InsertSource::Values(rows) => match rows.first().and_then(|r| r.get(i)) {
                    Some(e) if !matches!(e.kind, ExprKind::SetToDefault { .. }) => e.clone(),
                    _ => column_default(target, c.attnum, c.ty),
                },
                _ => return Err(PgError::internal("INSERT source without columns")),
            },
            None if c.dropped || c.generated.is_some() => BoundExpr::null(c.ty),
            None => column_default(target, c.attnum, c.ty),
        };
        sel.target_list.push(output(expr, format!("new.{}", c.name)));
    }
    Ok(())
}

fn conjoin(where_: Option<BoundExpr>, extra: BoundExpr) -> BoundExpr {
    match where_ {
        None => extra,
        Some(w) => BoundExpr {
            ty: pgarbor_types::TypeId::BOOL,
            kind: ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![w, extra] })),
        },
    }
}

/// Join an action with the affected rows and apply the rule's condition to it.
fn attach(action: &mut BoundStatement, source: &Source, qual: Option<&BoundExpr>) -> Result<()> {
    let join = |range_table: &mut Vec<RangeEntry>, from: &mut Vec<FromItem>| -> Result<u32> {
        range_table.push(source.entry.clone());
        let rt = u32::try_from(range_table.len()).map_err(|_| unsupported("this many range entries"))?;
        from.push(FromItem::Range(rt));
        Ok(rt)
    };
    let filter = |where_: &mut Option<BoundExpr>| {
        if let Some(q) = qual {
            *where_ = Some(conjoin(where_.take(), q.clone()));
        }
    };
    let (rt, home) = match action {
        BoundStatement::Update(u) => {
            let rt = join(&mut u.range_table, &mut u.from)?;
            filter(&mut u.where_);
            (rt, 0)
        }
        BoundStatement::Delete(d) => {
            let rt = join(&mut d.range_table, &mut d.using)?;
            filter(&mut d.where_);
            (rt, 0)
        }
        BoundStatement::Query(q) => match &mut q.body {
            QueryBody::Select(s) => {
                let rt = join(&mut s.range_table, &mut s.from)?;
                filter(&mut s.where_);
                s.has_sublinks = true;
                (rt, 0)
            }
            _ => return Err(unsupported("a set operation or VALUES as a rule action")),
        },
        BoundStatement::Insert(ins) => {
            as_query_source(ins)?;
            let InsertSource::Query(q) = &mut ins.source else {
                return Err(PgError::internal("rule INSERT action without a query source"));
            };
            let QueryBody::Select(s) = &mut q.body else {
                return Err(unsupported("INSERT from a set operation or VALUES lists as a rule action"));
            };
            let rt = join(&mut s.range_table, &mut s.from)?;
            filter(&mut s.where_);
            s.has_sublinks = true;
            (rt, 1)
        }
        _ => return Err(unsupported("this rule action")),
    };
    source.resolve(action, rt, home)
}

/// Turn a single-row `VALUES` / `DEFAULT VALUES` insert into `INSERT ... SELECT`, which can join.
fn as_query_source(ins: &mut BoundInsert) -> Result<()> {
    let mut sel = BoundSelect::empty();
    match &ins.source {
        InsertSource::Query(_) => return Ok(()),
        InsertSource::Values(rows) => {
            let [row] = rows.as_slice() else {
                return Err(unsupported("a multi-row INSERT as a rule action"));
            };
            for (e, a) in row.iter().zip(&ins.columns) {
                let column = ins.target.column(*a).ok_or_else(|| PgError::internal("INSERT column out of range"))?;
                let expr = match e.kind {
                    ExprKind::SetToDefault { .. } => column_default(&ins.target, *a, column.ty),
                    _ => e.clone(),
                };
                sel.target_list.push(output(expr, column.name.clone()));
            }
        }
        InsertSource::DefaultValues => {
            for c in ins.target.columns.iter().filter(|c| !c.dropped && c.generated.is_none()) {
                sel.target_list.push(output(column_default(&ins.target, c.attnum, c.ty), c.name.clone()));
                ins.columns.push(c.attnum);
            }
        }
    }
    let output = sel
        .target_list
        .iter()
        .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: None })
        .collect();
    ins.source = InsertSource::Query(Box::new(query_of(QueryBody::Select(Box::new(sel)), output)));
    Ok(())
}

/// `expr` moved `by` query levels deeper.
fn deepen(mut expr: BoundExpr, by: u32) -> Result<BoundExpr> {
    if by > 0 {
        walk_expr(&mut expr, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up >= depth {
                    c.levels_up += by;
                }
            }
            Ok(false)
        })?;
    }
    Ok(expr)
}

/// The statement itself, limited to the rows no conditional INSTEAD rule takes.
fn restrict(mut stmt: BoundStatement, source: &Source, conditions: Vec<BoundExpr>) -> Result<BoundStatement> {
    if conditions.is_empty() {
        return Ok(stmt);
    }
    let not_true = |arg: BoundExpr| BoundExpr {
        ty: pgarbor_types::TypeId::BOOL,
        kind: ExprKind::BooleanTest(Box::new(BooleanTest { arg, test: BoolTestKind::IsNotTrue })),
    };
    let width = source.width;
    match &mut stmt {
        BoundStatement::Insert(ins) => {
            // SELECT <new columns> FROM <rows> WHERE (cond) IS NOT TRUE
            let mut sel = BoundSelect::empty();
            sel.range_table = vec![source.entry.clone()];
            sel.from = vec![FromItem::Range(1)];
            sel.has_sublinks = true;
            for q in conditions {
                let mut q = not_true(q);
                walk_expr(&mut q, 0, &mut |e, depth| {
                    if let ExprKind::Column(c) = &mut e.kind {
                        if c.rt_index == OLD_MARK || c.rt_index == NEW_MARK {
                            if c.rt_index == NEW_MARK {
                                c.attnum += width;
                            }
                            c.rt_index = 1;
                            c.levels_up = depth;
                        }
                    }
                    Ok(false)
                })?;
                sel.where_ = Some(conjoin(sel.where_.take(), q));
            }
            let mut columns = Vec::new();
            for c in ins.target.columns.iter().filter(|c| !c.dropped && c.generated.is_none()) {
                sel.target_list.push(output(BoundExpr::column(0, 1, width + c.attnum, c.ty), c.name.clone()));
                columns.push(c.attnum);
                if c.identity.is_some() {
                    ins.overriding = Some(Overriding::System);
                }
            }
            let out = sel
                .target_list
                .iter()
                .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: None })
                .collect();
            ins.columns = columns;
            ins.source = InsertSource::Query(Box::new(query_of(QueryBody::Select(Box::new(sel)), out)));
        }
        BoundStatement::Update(_) | BoundStatement::Delete(_) => {
            let (target_rt, assignments, target) = match &stmt {
                BoundStatement::Update(u) => (u.target_rt, u.assignments.clone(), Some(u.target.clone())),
                BoundStatement::Delete(d) => (d.target_rt, Vec::new(), None),
                _ => return Err(PgError::internal("unexpected statement")),
            };
            let mut extra: Option<BoundExpr> = None;
            for q in conditions {
                let mut q = not_true(q);
                walk_expr(&mut q, 0, &mut |e, depth| {
                    let ExprKind::Column(c) = &mut e.kind else { return Ok(false) };
                    if c.rt_index != OLD_MARK && c.rt_index != NEW_MARK {
                        return Ok(false);
                    }
                    let attnum = c.attnum;
                    let new = c.rt_index == NEW_MARK;
                    c.rt_index = target_rt;
                    c.levels_up = depth;
                    if new {
                        let value = assignments.iter().find(|a| a.targets.iter().any(|t| t.attnum == attnum));
                        if let Some(a) = value {
                            let replacement = match (&a.value.kind, &target) {
                                (ExprKind::SetToDefault { .. }, Some(t)) => column_default(t, attnum, e.ty),
                                _ => a.value.clone(),
                            };
                            *e = deepen(replacement, depth)?;
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })?;
                extra = Some(conjoin(extra, q));
            }
            if let Some(extra) = extra {
                match &mut stmt {
                    BoundStatement::Update(u) => u.where_ = Some(conjoin(u.where_.take(), extra)),
                    BoundStatement::Delete(d) => d.where_ = Some(conjoin(d.where_.take(), extra)),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(stmt)
}

/// The statement's RETURNING list with each target column replaced by the rule's RETURNING expression.
fn substitute_returning(stmt: &BoundStatement, provided: &[TargetEntry]) -> Result<Vec<TargetEntry>> {
    let (list, target_rt) = match stmt {
        BoundStatement::Insert(i) => (&i.returning, 1),
        BoundStatement::Update(u) => (&u.returning, u.target_rt),
        BoundStatement::Delete(d) => (&d.returning, d.target_rt),
        _ => return Err(PgError::internal("RETURNING of a non-DML statement")),
    };
    let provided: Vec<&TargetEntry> = provided.iter().filter(|t| !t.junk).collect();
    let relation = target_of(stmt).map(|(t, _)| t.oid);
    let mut out = list.clone();
    for target in &mut out {
        // A column of the statement's target stays that relation's column in the row description.
        if let (ExprKind::Column(c), Some(table)) = (&target.expr.kind, relation) {
            if c.levels_up == 0 && c.rt_index == target_rt && c.attnum > 0 {
                target.origin = Some(ColumnOrigin { table, attnum: c.attnum });
            }
        }
        walk_expr(&mut target.expr, 0, &mut |e, depth| {
            let ExprKind::Column(c) = &e.kind else { return Ok(false) };
            if c.levels_up != depth {
                return Ok(false);
            }
            let value = usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| provided.get(i));
            match value {
                Some(v) if c.rt_index == target_rt => {
                    *e = deepen(v.expr.clone(), depth)?;
                    Ok(true)
                }
                _ => Err(unsupported("this RETURNING list on a table with rules")),
            }
        })?;
    }
    Ok(out)
}
