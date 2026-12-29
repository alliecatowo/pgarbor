//! Query rewriting by the rules of a data-modifying statement's target (PG `rewriteHandler.c`
//! `RewriteQuery` and `rewriteManip.c`).
//!
//! PG merges the statement's range table into every action. Here the statement becomes a derived table
//! with one row per affected row, holding the OLD columns followed by the NEW columns; each action
//! joins it and reads OLD and NEW from it.
use pgarbor_catalog::model::{acl_mode, IdentityKind, RelKind, Relation, Rule, TriggerEvent, TriggerTiming};
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::context::{BindContext, Binder};
use super::view_dml::ViewInfo;
use super::rule_ddl::{bind_action, bind_qual, NEW_RT, OLD_RT};
use super::returning::null_unless_row;
use super::rule_walk::{walk_expr, walk_stmt};
use super::target_table::DmlKind;
use crate::ir::{
    AccessNeeded, Assignment, BoolExpr, BoolOp, BoolTestKind, BooleanTest, BoundCte, BoundExpr, BoundInsert, BoundQuery,
    BoundRewritten, BoundSelect, BoundStatement, BoundValues, ColumnOrigin, CteBody, ExprKind, FromItem, InsertSource,
    OutputColumn, Overriding, PseudoRelation, QueryBody, RangeColumn, RangeEntry, RangeKind, RowExpr, RulePrivilege,
    TargetEntry, TargetTable,
};

/// Placeholders for the OLD / NEW level while a condition or action is restructured.
const OLD_MARK: u32 = u32::MAX - 1;
const NEW_MARK: u32 = u32::MAX;

/// Range alias of the rows of a multi-row VALUES action.
const ACTION_VALUES: &str = "*rule_action_values*";

fn unsupported(what: &str) -> PgError { PgError::unimplemented("SQL-28", what) }
fn limit_exceeded(what: &str) -> PgError { PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, what) }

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

/// The rules that fire for `kind` on `rel`, in name order. PG `ExecUpdateRules`-style filtering on
/// `ev_enabled`: `A` always, `R` only under `session_replication_role = replica`, `O` only otherwise.
fn firing(rel: &Relation, kind: DmlKind, replica: bool) -> Vec<Rule> {
    let code = event_code(kind);
    let mut rules: Vec<Rule> = rel
        .rules
        .iter()
        .filter(|r| r.event == code && match r.enabled {
            b'A' => true,
            b'R' => replica,
            b'O' => !replica,
            _ => false,
        })
        .cloned()
        .collect();
    rules.sort_by(|a, b| a.name.cmp(&b.name));
    rules
}

/// Whether `rel` (a view) takes `kind` statements through its rules instead of automatic updating.
pub fn has_instead_rule(rel: &Relation, kind: DmlKind, replica: bool) -> bool {
    firing(rel, kind, replica).iter().any(|r| r.instead && r.qual.is_none())
}

/// Whether `rel` (a view) has a conditional INSTEAD rule for `kind` and no unconditional one. PG
/// never rewrites such a statement automatically, so it is refused rather than run on the base table.
pub fn has_conditional_instead_rule(rel: &Relation, kind: DmlKind, replica: bool) -> bool {
    let rules = firing(rel, kind, replica);
    rules.iter().any(|r| r.instead && r.qual.is_some()) && !rules.iter().any(|r| r.instead && r.qual.is_none())
}

/// Whether a `kind` statement on view `rel` is bound against the view itself.
pub(super) fn takes_view_as_written(b: &Binder, rel: &Relation, kind: DmlKind) -> bool {
    b.plain_view == Some(rel.oid)
        || has_instead_rule(rel, kind, b.env.replica_role())
        || match &b.merge_kinds {
            Some(kinds) => triggers_handle_merge(b, rel.oid, kinds),
            None => has_instead_of_trigger(b, rel.oid, kind),
        }
}

/// Whether INSTEAD OF triggers carry out every change a MERGE into `view` can make.
pub(super) fn triggers_handle_merge(b: &Binder, view: Oid, kinds: &[DmlKind]) -> bool {
    !kinds.is_empty() && kinds.iter().all(|k| has_instead_of_trigger(b, view, *k))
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

/// An UPDATE or DELETE that `view`'s INSTEAD OF triggers handle finds its rows by running the view: make
/// the target's range-table entry the view's query. Other targets are left alone.
pub(super) fn read_triggered_view(
    b: &mut Binder,
    view: Oid,
    kind: DmlKind,
    range_table: &mut [RangeEntry],
    target_rt: u32,
) -> Result<()> {
    let env = b.env;
    let Some(rel) = env.snapshot().relation(view).filter(|r| r.kind == RelKind::View) else { return Ok(()) };
    // An unconditional INSTEAD rule replaces the statement; after any other rule it still runs.
    let replica = b.env.replica_role();
    let replaced = has_instead_rule(rel, kind, replica) && !has_conditional_instead_rule(rel, kind, replica);
    if !has_instead_of_trigger(b, view, kind) || replaced {
        return Ok(());
    }
    read_view(b, view, range_table, target_rt)
}

/// Make the target's range-table entry the query of view `view`.
pub(super) fn read_view(b: &mut Binder, view: Oid, range_table: &mut [RangeEntry], target_rt: u32) -> Result<()> {
    let env = b.env;
    let Some(rel) = env.snapshot().relation(view).filter(|r| r.kind == RelKind::View) else { return Ok(()) };
    let query = super::from::bind_view_query(b, rel, None)?;
    let entry = (target_rt as usize)
        .checked_sub(1)
        .and_then(|i| range_table.get_mut(i))
        .ok_or_else(|| PgError::internal("target of a view statement is not in its range table"))?;
    entry.kind = RangeKind::Subquery { query: Box::new(query) };
    Ok(())
}

/// Called before a `kind` statement is retargeted through the views of `info`. A conditional INSTEAD rule
/// makes a view not updatable; when other rules have to fire on the way, the views are remembered for
/// [`bind_levels`].
pub(super) fn check_auto_update(b: &mut Binder, info: &ViewInfo, kind: DmlKind) -> Result<()> {
    let env = b.env;
    let mut ruled = false;
    for level in &info.levels {
        let rules = env.snapshot().relation(level.view_oid).map(|r| firing(r, kind, env.replica_role())).unwrap_or_default();
        if rules.iter().any(|r| r.instead) {
            return Err(super::view_dml::conditional_rule_error(kind, &level.view_name));
        }
        ruled |= rules.iter().any(|r| !r.actions.is_empty());
    }
    let stops_at_view = info
        .base
        .and_then(|o| env.snapshot().relation(o))
        .is_some_and(|r| r.kind == RelKind::View && !firing(r, kind, b.env.replica_role()).is_empty());
    if ruled || stops_at_view {
        b.ruled_views = info.levels.iter().map(|l| l.view_oid).collect();
    }
    Ok(())
}

/// A data-modifying statement bound once for every relation it is directed at in turn. PG retargets a
/// statement on an updatable view one view at a time and applies the rules of each relation it reaches.
pub struct Levels {
    /// The statement against the relation it names.
    pub stmt: BoundStatement,
    /// The same statement against each relation underneath, ending with the one that is modified. Empty
    /// when no view on the way has rules to apply.
    updated: Vec<BoundStatement>,
}

impl Levels {
    fn single(stmt: BoundStatement) -> Levels {
        Levels { stmt, updated: Vec::new() }
    }

    /// The rules that fire for the statement, in the order their queries run.
    fn rules(&self, b: &Binder) -> Vec<Rule> {
        let targets: Vec<(Oid, DmlKind)> =
            std::iter::once(&self.stmt).chain(&self.updated).filter_map(|s| target_of(s).map(|(t, k)| (t.oid, k))).collect();
        rules_of(b, targets)
    }
}

/// The rules on `targets` (outermost relation first) in the order their queries run: an INSERT runs before
/// the actions its rules add, UPDATE and DELETE after them.
fn rules_of(b: &Binder, mut targets: Vec<(Oid, DmlKind)>) -> Vec<Rule> {
    if targets.first().is_some_and(|(_, k)| *k == DmlKind::Insert) {
        targets.reverse();
    }
    targets
        .into_iter()
        .filter_map(|(oid, kind)| b.env.snapshot().relation(oid).map(|r| firing(r, kind, b.env.replica_role())))
        .flatten()
        .collect()
}

/// Bind a statement with `bind`, and again for every view it passes through when rules fire on the way:
/// they see the rows of their own view, not those of the base table.
pub(super) fn bind_levels<'a>(
    b: &mut Binder<'a>,
    mut bind: impl FnMut(&mut Binder<'a>) -> Result<BoundStatement>,
) -> Result<Levels> {
    // Binding an INSERT takes its OVERRIDING clause; each further binding needs it too.
    let overriding = b.overriding;
    let last = bind(b)?;
    let views = std::mem::take(&mut b.ruled_views);
    if views.is_empty() || !is_dml(&last) {
        return Ok(Levels::single(last));
    }
    let notices = b.notices.len();
    let mut bound = Vec::with_capacity(views.len());
    for view in views {
        b.overriding = overriding;
        let outer = b.plain_view.replace(view);
        let stmt = bind(b);
        b.plain_view = outer;
        b.ruled_views.clear();
        bound.push(stmt?);
    }
    b.notices.truncate(notices);
    bound.push(last);
    let stmt = bound.remove(0);
    Ok(Levels { stmt, updated: bound })
}

fn target_of(stmt: &BoundStatement) -> Option<(&TargetTable, DmlKind)> {
    match stmt {
        BoundStatement::Insert(i) => Some((&i.target, DmlKind::Insert)),
        BoundStatement::Update(u) => Some((&u.target, DmlKind::Update)),
        BoundStatement::Delete(d) => Some((&d.target, DmlKind::Delete)),
        _ => None,
    }
}

fn is_dml(stmt: &BoundStatement) -> bool {
    target_of(stmt).is_some()
}

/// Apply the rules to a data-modifying statement in WITH (PG `RewriteQuery` on the CTEs): the one action of an
/// unconditional DO INSTEAD rule takes its place, and whatever else rules would do is refused. Returns the statement
/// to run and what the one written needs on its target.
pub fn rewrite_nested(b: &mut Binder, stmt: BoundStatement) -> Result<(BoundStatement, Vec<RulePrivilege>)> {
    let views = std::mem::take(&mut b.ruled_views);
    if let BoundStatement::Merge(m) = &stmt {
        reject_merge(b, m.target.oid)?;
        return Ok((stmt, Vec::new()));
    }
    let Some((target, kind)) = target_of(&stmt) else { return Ok((stmt, Vec::new())) };
    let Some(rel) = b.env.snapshot().relation(target.oid) else { return Ok((stmt, Vec::new())) };
    check_on_conflict(&stmt, rel, b.env.replica_role())?;
    // A retargeted view statement is subject to the rules of the views too, not only the base table's.
    let through_view = !views.is_empty();
    let mut rules = rules_of(b, views.into_iter().chain([target.oid]).map(|oid| (oid, kind)).collect());
    rules.retain(|r| r.instead || !r.actions.is_empty());
    if rules.is_empty() {
        return Ok((stmt, Vec::new()));
    }
    let refused = if rules.iter().any(|r| r.instead && r.actions.is_empty() && r.qual.is_none()) {
        Some("DO INSTEAD NOTHING rules are not supported for data-modifying statements in WITH")
    } else if rules.iter().any(|r| r.instead && r.qual.is_some()) {
        Some("conditional DO INSTEAD rules are not supported for data-modifying statements in WITH")
    } else if rules.iter().any(|r| !r.instead) {
        Some("DO ALSO rules are not supported for data-modifying statements in WITH")
    } else if rules.iter().map(|r| r.actions.len()).sum::<usize>() > 1 {
        Some("multi-statement DO INSTEAD rules are not supported for data-modifying statements in WITH")
    } else {
        None
    };
    if let Some(message) = refused {
        return Err(feature(message));
    }
    if through_view {
        return Err(unsupported("a data-modifying statement in WITH on a view with rules"));
    }
    let levels = Levels { stmt, updated: Vec::new() };
    let BoundStatement::Rewritten(rewritten) = rewrite(b, levels)? else {
        return Err(PgError::internal("a statement with an INSTEAD rule was not rewritten"));
    };
    let BoundRewritten { mut queries, requires, .. } = *rewritten;
    match (queries.pop(), queries.is_empty()) {
        (Some(BoundStatement::Notify { .. }), true) => {
            Err(feature("DO INSTEAD NOTIFY rules are not supported for data-modifying statements in WITH"))
        }
        (Some(query), true) if target_of(&query).is_some() => Ok((query, requires)),
        _ => Err(unsupported("this rule action for a data-modifying statement in WITH")),
    }
}

/// Rewrite a top-level statement; statements no rule applies to are returned unchanged.
pub fn rewrite(b: &mut Binder, levels: Levels) -> Result<BoundStatement> {
    if let BoundStatement::Merge(m) = &levels.stmt {
        reject_merge(b, m.target.oid)?;
        return Ok(levels.stmt);
    }
    let Some((target, kind)) = target_of(&levels.stmt) else { return Ok(levels.stmt) };
    if levels.updated.is_empty() {
        let Some(rel) = b.env.snapshot().relation(target.oid) else { return Ok(levels.stmt) };
        check_on_conflict(&levels.stmt, rel, b.env.replica_role())?;
        if firing(rel, kind, b.env.replica_role()).is_empty() {
            return Ok(levels.stmt);
        }
    }
    let default_tag = match kind {
        DmlKind::Update => "UPDATE 0",
        DmlKind::Delete => "DELETE 0",
        DmlKind::Insert | DmlKind::Copy => "INSERT 0 0",
    };
    let mut stack = Vec::new();
    let mut requires = Vec::new();
    let (queries, tag_query) = rewrite_one(b, levels, &mut stack, &mut requires)?;
    Ok(BoundStatement::Rewritten(Box::new(BoundRewritten { queries, tag_query, default_tag, requires })))
}

/// PG refuses a MERGE into a relation that has any rule besides a view's own SELECT rule, whatever the
/// actions of the MERGE are.
pub(super) fn reject_merge(b: &Binder, target: Oid) -> Result<()> {
    let Some(rel) = b.env.snapshot().relation(target) else { return Ok(()) };
    if [DmlKind::Insert, DmlKind::Update, DmlKind::Delete].iter().any(|kind| !firing(rel, *kind, b.env.replica_role()).is_empty()) {
        return Err(feature(format!("cannot execute MERGE on relation \"{}\"", rel.name))
            .with_detail("MERGE is not supported for relations with rules."));
    }
    Ok(())
}

type Queries = (Vec<BoundStatement>, Option<usize>);

/// Rewrite the DML of `COPY (query) TO`. COPY runs exactly one query (PG `BeginCopyTo`), so rules that
/// leave none, add to it or depend on a condition are rejected.
pub(super) fn rewrite_copy_query(b: &mut Binder, levels: Levels) -> Result<(BoundStatement, Vec<RulePrivilege>)> {
    let mut rules = levels.rules(b);
    rules.retain(|r| !r.actions.is_empty());
    let (mut queries, requires) = match rewrite(b, levels)? {
        BoundStatement::Rewritten(rewritten) => (rewritten.queries, rewritten.requires),
        stmt => return Ok((stmt, Vec::new())),
    };
    match (queries.pop(), queries.is_empty()) {
        (Some(BoundStatement::Notify { .. }), true) => Err(feature("COPY query must not be a utility command")),
        (Some(query), true) => Ok((query, requires)),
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
fn privileges_of(stmt: &BoundStatement) -> Vec<RulePrivilege> {
    let mut needs = target_privileges(stmt);
    // PG checks the whole range table of the statement as written, in order: the FROM relations that
    // a rule replaces away still need SELECT before anything a rule action needs.
    let (range_table, target_rt) = match stmt {
        BoundStatement::Update(u) => (&u.range_table, u.target_rt),
        BoundStatement::Delete(d) => (&d.range_table, d.target_rt),
        _ => return needs,
    };
    for (at, entry) in (1u32..).zip(range_table) {
        if at == target_rt || !entry.access.select {
            continue;
        }
        if let RangeKind::Relation { oid, pseudo: None, .. } = &entry.kind {
            needs.push(RulePrivilege {
                table: *oid,
                mode: acl_mode::SELECT,
                columns: entry.access.select_cols.clone(),
                check_as: entry.access.check_as,
            });
        }
    }
    needs
}

/// The target's own privileges, and what it requires of its relation first.
fn target_privileges(stmt: &BoundStatement) -> Vec<RulePrivilege> {
    let (target, mode, columns) = match stmt {
        BoundStatement::Insert(i) => (&i.target, acl_mode::INSERT, i.columns.clone()),
        BoundStatement::Update(u) => {
            let assigned = u.assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
            (&u.target, acl_mode::UPDATE, assigned)
        }
        BoundStatement::Delete(d) => (&d.target, acl_mode::DELETE, Vec::new()),
        _ => return Vec::new(),
    };
    let mut needs = target.requires.clone();
    needs.push(RulePrivilege { table: target.oid, mode, columns, check_as: target.check_as });
    needs
}

/// ON CONFLICT cannot be combined with an `INSERT` rule that produces a statement, nor with any `UPDATE`
/// rule (the conflict action would bypass it), whether or not an `INSERT` rule exists.
fn check_on_conflict(stmt: &BoundStatement, rel: &Relation, replica: bool) -> Result<()> {
    let BoundStatement::Insert(insert) = stmt else { return Ok(()) };
    if insert.on_conflict.is_some() && rules_refuse_on_conflict(rel, replica) {
        return Err(on_conflict_over_rules());
    }
    Ok(())
}

/// Whether `rel` has rules under which PG's rewriter refuses an `INSERT ... ON CONFLICT` (rules that
/// would run an action, or any UPDATE rule).
pub(super) fn rules_refuse_on_conflict(rel: &Relation, replica: bool) -> bool {
    firing(rel, DmlKind::Insert, replica).iter().any(|r| !r.actions.is_empty()) || !firing(rel, DmlKind::Update, replica).is_empty()
}

/// PG `RewriteQuery`: the error of an `INSERT ... ON CONFLICT` into a table with such rules.
pub(super) fn on_conflict_over_rules() -> PgError {
    feature("INSERT with ON CONFLICT clause cannot be used with table that has INSERT or UPDATE rules")
}

/// The WITH list of a data-modifying statement.
fn ctes_of(stmt: &BoundStatement) -> &[BoundCte] {
    match stmt {
        BoundStatement::Insert(i) => &i.ctes,
        BoundStatement::Update(u) => &u.ctes,
        BoundStatement::Delete(d) => &d.ctes,
        _ => &[],
    }
}

/// Apply the rules of the relation `levels.stmt` names. The statement against the next relation, if any,
/// replaces it in the result and is rewritten in turn (PG `rewriteTargetView` inside `RewriteQuery`).
fn rewrite_one(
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
    if let ExprKind::Column(c) = &mut e.kind {
        if c.levels_up == depth && (c.rt_index == OLD_RT || c.rt_index == NEW_RT) {
            c.rt_index = if c.rt_index == OLD_RT { OLD_MARK } else { NEW_MARK };
        }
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

/// What an UPDATE or DELETE gives to an action that reads neither OLD nor NEW, when its own condition does not
/// read the target either: PG `rewriteRuleAction` then leaves the target out, so the action runs once, or once
/// per row of the other relations, however many rows the target has.
struct Unread {
    /// The rows of the other relations, along with the WITH list; `None` without either.
    source: Option<Source>,
    /// The condition of the statement, when there is no source to apply it.
    where_: Option<BoundExpr>,
}

/// The affected rows of the statement being rewritten.
#[derive(Clone)]
struct Source {
    entry: RangeEntry,
    /// Attribute slots of the target; NEW column `a` is source column `width + a`.
    width: i16,
    /// Which attribute slots are dropped columns, which a whole-row reference leaves out.
    dropped: Vec<bool>,
    /// Columns an UPDATE sets together from one sub-SELECT: a rule cannot read their NEW values.
    set_together: Vec<i16>,
    /// The target in the source's own range table; `None` for an INSERT, whose rows have no version yet.
    target_rt: Option<u32>,
    /// System columns that rules read, in the order they follow the OLD and NEW columns.
    system: Vec<i16>,
}

/// The new value of column `attnum` as one expression of its own (PG `ReplaceVarFromTargetList`, which
/// refuses a column whose value reads the output of a multiple assignment's sub-select).
fn assigned_value(a: &Assignment, attnum: i16) -> Option<&BoundExpr> {
    let value = match &a.value.kind {
        _ if a.targets.len() == 1 => Some(&a.value),
        ExprKind::Row(row) => a.targets.iter().position(|t| t.attnum == attnum).and_then(|i| row.args.get(i)),
        _ => None,
    };
    value.filter(|v| !reads_row_source(v))
}

/// Whether `value` stores output of a `(..) = (SELECT ..)` item, as a whole or into a part of the column.
/// A comparison of a row with a sub-select reads its sub-select's fields too, but stores none of them.
fn reads_row_source(value: &BoundExpr) -> bool {
    match &value.kind {
        ExprKind::SubLink(link) => link.kind == crate::ir::SubLinkKind::Row,
        ExprKind::FieldSelect(select) => reads_row_source(&select.arg),
        ExprKind::SubscriptAssign(s) => reads_row_source(&s.value) || reads_row_source(&s.container),
        ExprKind::FieldAssign(f) => reads_row_source(&f.value) || reads_row_source(&f.container),
        ExprKind::Row(row) => row.args.iter().any(reads_row_source),
        _ => false,
    }
}

fn set_together_error() -> PgError {
    feature(
        "NEW variables in ON UPDATE rules cannot reference columns that are part of a multiple assignment in the \
         subject UPDATE command",
    )
}

/// The system columns of OLD and NEW that the placeholders below `e` read.
fn note_system(e: &BoundExpr, found: &mut Vec<i16>) {
    if let ExprKind::Column(c) = &e.kind {
        if (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK) && c.attnum < 0 && !found.contains(&c.attnum) {
            found.push(c.attnum);
        }
    }
}

impl Source {
    /// Make the rows carry the system columns `attnums` too. As in PostgreSQL those of NEW are the ones
    /// of the row an UPDATE replaces, and NULL for a row that an INSERT is about to add.
    fn carry_system(&mut self, attnums: &[i16]) -> Result<()> {
        for &attnum in attnums {
            if self.system.contains(&attnum) {
                continue;
            }
            let RangeKind::Subquery { query } = &mut self.entry.kind else {
                return Err(PgError::internal("rule rows are not a query"));
            };
            let QueryBody::Select(sel) = &mut query.body else {
                return Err(PgError::internal("rule rows are not a SELECT"));
            };
            let ty = super::scope::system_type(attnum);
            let expr = match self.target_rt {
                Some(rt) => BoundExpr::column(0, rt, attnum, ty),
                None => BoundExpr::null(ty),
            };
            let name = super::scope::system_name(attnum).unwrap_or_default().to_string();
            sel.target_list.push(output(expr, name.clone()));
            query.output.push(OutputColumn { name: name.clone(), ty, origin: None });
            self.entry.columns.push(RangeColumn { name, ty, dropped: false, mark: Default::default() });
            self.system.push(attnum);
        }
        Ok(())
    }

    /// The source column that holds the system column `attnum`.
    fn system_column(&self, attnum: i16) -> Result<i16> {
        let before = self.system.iter().position(|a| *a == attnum);
        before
            .and_then(|i| i16::try_from(i).ok())
            .and_then(|i| self.width.checked_mul(2)?.checked_add(i)?.checked_add(1))
            .ok_or_else(|| PgError::internal("system column missing from the rule rows"))
    }

    /// Point every placeholder below `stmt` at range entry `rt` of the level `home` levels deep.
    fn resolve(&self, stmt: &mut BoundStatement, rt: u32, home: u32) -> Result<()> {
        walk_stmt(stmt, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.rt_index == OLD_MARK || c.rt_index == NEW_MARK {
                    if depth < home {
                        return Err(unsupported("OLD or NEW in this part of a rule action"));
                    }
                    if c.attnum < 0 {
                        c.attnum = self.system_column(c.attnum)?;
                        c.rt_index = rt;
                        c.levels_up = depth - home;
                        return Ok(false);
                    }
                    if c.attnum == 0 {
                        let new = c.rt_index == NEW_MARK;
                        e.kind = ExprKind::Row(Box::new(self.whole_row(new, rt, depth - home)?));
                        return Ok(true);
                    }
                    if c.rt_index == NEW_MARK {
                        if self.set_together.contains(&c.attnum) {
                            return Err(set_together_error());
                        }
                        c.attnum += self.width;
                    }
                    c.rt_index = rt;
                    c.levels_up = depth - home;
                }
            }
            Ok(false)
        })
    }

    /// The OLD or NEW row as a `ROW(..)` of the source's columns.
    fn whole_row(&self, new: bool, rt: u32, levels_up: u32) -> Result<RowExpr> {
        if new && !self.set_together.is_empty() {
            return Err(set_together_error());
        }
        let skip = if new { self.width } else { 0 };
        let mut row = RowExpr { args: Vec::new(), names: Vec::new(), explicit_cast: false, join_alias: None, version: None };
        for (i, _) in (1..=self.width).zip(&self.dropped).filter(|(_, dropped)| !**dropped) {
            let attnum = skip + i;
            let column = usize::try_from(attnum - 1)
                .ok()
                .and_then(|at| self.entry.columns.get(at))
                .ok_or_else(|| PgError::internal("rule row column out of range"))?;
            row.args.push(BoundExpr::column(levels_up, rt, attnum, column.ty));
            row.names.push(column.name.split_once('.').map_or(column.name.as_str(), |(_, n)| n).to_string());
        }
        Ok(row)
    }

    /// See [`Unread`].
    fn without_target(&self, stmt: &BoundStatement) -> Result<Option<Unread>> {
        let (target_rt, where_, others) = match stmt {
            BoundStatement::Update(u) => (u.target_rt, &u.where_, u.from.len()),
            BoundStatement::Delete(d) => (d.target_rt, &d.where_, d.using.len()),
            _ => return Ok(None),
        };
        let mut reads_target = false;
        if let Some(w) = where_ {
            walk_expr(&mut w.clone(), 0, &mut |e, depth| {
                reads_target |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == target_rt);
                Ok(reads_target)
            })?;
        }
        if reads_target {
            return Ok(None);
        }
        if others == 0 && ctes_of(stmt).is_empty() {
            return Ok(Some(Unread { source: None, where_: where_.clone() }));
        }
        let mut source = self.clone();
        let RangeKind::Subquery { query } = &mut source.entry.kind else {
            return Err(PgError::internal("rule rows are not a query"));
        };
        let QueryBody::Select(sel) = &mut query.body else {
            return Err(PgError::internal("rule rows are not a SELECT"));
        };
        sel.from.remove(0);
        sel.where_ = where_.clone();
        for target in &mut sel.target_list {
            target.expr = BoundExpr::null(target.expr.ty);
        }
        Ok(Some(Unread { source: Some(source), where_: None }))
    }

    fn of(b: &mut Binder, stmt: &BoundStatement, rel: &Relation) -> Result<Source> {
        let width = i16::try_from(rel.columns.len()).map_err(|_| limit_exceeded("too many columns"))?;
        let nulls = |prefix: &str| -> Vec<TargetEntry> {
            rel.columns.iter().map(|c| output(BoundExpr::null(c.type_id), format!("{prefix}.{}", c.name))).collect()
        };
        let mut sel = BoundSelect::empty();
        let mut set_together = Vec::new();
        let target_rt = match stmt {
            BoundStatement::Update(upd) => Some(upd.target_rt),
            BoundStatement::Delete(del) => Some(del.target_rt),
            _ => None,
        };
        match stmt {
            BoundStatement::Insert(ins) => {
                sel.target_list = nulls("old");
                insert_rows(ins, &mut sel)?;
            }
            BoundStatement::Update(upd) => {
                let (range_table, remaining) = dml_range_table(b, &upd.range_table, upd.target_rt, rel, &upd.policies)?;
                sel.range_table = range_table;
                sel.from = std::iter::once(FromItem::Range(upd.target_rt)).chain(upd.from.clone()).collect();
                sel.where_ = with_policies(rel, &remaining, &upd.where_);
                sel.target_list = old_columns(rel, upd.target_rt);
                let first_new = sel.target_list.len();
                for c in &rel.columns {
                    let assigned = upd
                        .assignments
                        .iter()
                        .find_map(|a| a.targets.iter().any(|t| t.attnum == c.attnum).then_some(a));
                    let expr = match assigned {
                        Some(a) => match assigned_value(a, c.attnum) {
                            Some(v) if matches!(v.kind, ExprKind::SetToDefault { .. }) => {
                                column_default(&upd.target, c.attnum, c.type_id)
                            }
                            Some(v) => v.clone(),
                            None => {
                                set_together.push(c.attnum);
                                BoundExpr::null(c.type_id)
                            }
                        },
                        None if c.dropped => BoundExpr::null(c.type_id),
                        None => BoundExpr::column(0, upd.target_rt, c.attnum, c.type_id),
                    };
                    sel.target_list.push(output(expr, format!("new.{}", c.name)));
                }
                if let Some(new) = sel.target_list.get_mut(first_new..) {
                    expand_generated(&upd.target, new)?;
                }
            }
            BoundStatement::Delete(del) => {
                let (range_table, remaining) = dml_range_table(b, &del.range_table, del.target_rt, rel, &del.policies)?;
                sel.range_table = range_table;
                sel.from = std::iter::once(FromItem::Range(del.target_rt)).chain(del.using.clone()).collect();
                sel.where_ = with_policies(rel, &remaining, &del.where_);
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
        let columns = output.iter().map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() }).collect();
        // The statement's WITH list goes with the rows it produces: references from `sel` keep their
        // level, and the action that reads the rows runs each CTE once.
        let mut rows = query_of(QueryBody::Select(Box::new(sel)), output);
        rows.ctes = ctes_of(stmt).to_vec();
        let entry = RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(rows) },
            alias: crate::ir::RULE_ROWS_ALIAS.to_string(),
            columns,
            lateral: false,
            visible: false,
            written_alias: false,
            access: AccessNeeded::default(),
        };
        let dropped = rel.columns.iter().map(|c| c.dropped).collect();
        Ok(Source { entry, width, dropped, set_together, target_rt, system: Vec::new() })
    }
}

pub(super) fn query_of(body: QueryBody, output: Vec<OutputColumn>) -> BoundQuery {
    BoundQuery {
        ctes: Vec::new(),
        body,
        output,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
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
/// When a `security_barrier` view with rules sits under another `security_barrier` view, PG 18.7
/// keeps the outer barrier quals on the inner view's subquery scan (bug #17972).
fn dml_range_table(
    b: &mut Binder,
    rt: &[RangeEntry],
    target_rt: u32,
    rel: &Relation,
    policies: &[BoundExpr],
) -> Result<(Vec<RangeEntry>, Vec<BoundExpr>)> {
    let mut range_table = rt.to_vec();
    let entry = (target_rt as usize)
        .checked_sub(1)
        .and_then(|i| range_table.get_mut(i))
        .ok_or_else(|| PgError::internal("DML target range entry missing"))?;
    // `privileges_of` covers what the statement needs on its target; the rows read for the rules need nothing.
    entry.access = AccessNeeded { check_as: entry.access.check_as, ..AccessNeeded::default() };
    let mut remaining = policies.to_vec();
    if rel.kind == RelKind::View {
        let mut query = super::view_dml::bind_view_query(b, rel)?;
        if super::ddl_view::is_security_barrier(rel) && !policies.is_empty() {
            entry.access.view = Some(rel.oid);
            remaining = push_policies_into_view(&mut query, target_rt, &remaining)?;
        }
        entry.kind = RangeKind::Subquery { query: Box::new(query) };
    }
    Ok((range_table, remaining))
}

/// Push outer `security_barrier` policies into a bare single-SELECT ruled `security_barrier` view
/// when safe (no WHERE/GROUP BY/HAVING/DISTINCT/LIMIT/OFFSET/windows/aggs/SRFs and column refs map
/// directly to non-sublink target entries). Unpushed policies stay in the returned `Vec`.
fn push_policies_into_view(query: &mut BoundQuery, target_rt: u32, policies: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
    let can_push = query.ctes.is_empty()
        && query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && !query.limit_all
        && query.locking.is_empty();
    let QueryBody::Select(sel) = &mut query.body else { return Ok(policies.to_vec()) };
    let bare = can_push
        && sel.where_.is_none()
        && sel.having.is_none()
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, crate::ir::DistinctSpec::None)
        && sel.windows.is_empty()
        && !sel.has_aggs
        && !sel.has_windows
        && !sel.has_target_srfs;
    if !bare {
        return Ok(policies.to_vec());
    }
    let visible: Vec<BoundExpr> = sel.target_list.iter().filter(|t| !t.junk).map(|t| t.expr.clone()).collect();
    let mut remaining = Vec::new();
    for policy in policies {
        let mut mapped = policy.clone();
        let mut ok = true;
        walk_expr(&mut mapped, 0, &mut |e, depth| {
            let ExprKind::Column(c) = &e.kind else { return Ok(false) };
            if c.levels_up != depth {
                return Ok(false);
            }
            if c.rt_index != target_rt || c.attnum < 1 {
                ok = false;
                return Ok(true);
            }
            let Some(expr) = usize::try_from(c.attnum - 1).ok().and_then(|i| visible.get(i)) else {
                ok = false;
                return Ok(true);
            };
            if expr.contains_sublink() {
                ok = false;
                return Ok(true);
            }
            *e = super::scope::shift_levels(expr.clone(), depth)?;
            Ok(true)
        })?;
        if ok {
            sel.has_sublinks |= mapped.contains_sublink();
            sel.where_ = Some(conjoin(sel.where_.take(), mapped));
        } else {
            remaining.push(policy.clone());
        }
    }
    Ok(remaining)
}

fn column_default(target: &TargetTable, attnum: i16, ty: pgarbor_types::TypeId) -> BoundExpr {
    target.column(attnum).and_then(|c| c.default.clone()).unwrap_or_else(|| BoundExpr::null(ty))
}

/// The NEW value of a stored generated column that the rule's UPDATE does not set: its generation
/// expression over the NEW values of the other columns (PG adds generated columns to the target list
/// before rules are fired, so a rule condition reads the recomputed value). `None` for other columns.
fn new_generated(
    target: &TargetTable,
    attnum: i16,
    target_rt: u32,
    assignments: &[Assignment],
    depth: u32,
) -> Result<Option<BoundExpr>> {
    let Some((_, generation)) = target.column(attnum).and_then(|c| c.generated.as_ref()) else { return Ok(None) };
    let expr = generation.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        let ExprKind::Column(c) = &x.kind else { return Ok(x) };
        if c.levels_up != 0 || c.rt_index != 1 {
            return Ok(x);
        }
        if c.attnum == -6 {
            return Ok(BoundExpr::constant(pgarbor_types::Datum::Oid(target.oid), x.ty));
        }
        let assigned = assignments.iter().find(|a| a.targets.iter().any(|t| t.attnum == c.attnum));
        match assigned {
            Some(a) => deepen(assigned_value(a, c.attnum).ok_or_else(set_together_error)?.clone(), depth),
            None => Ok(BoundExpr::column(depth, target_rt, c.attnum, x.ty)),
        }
    })?;
    Ok(Some(expr))
}

/// Fill in the NEW values of generated columns: each is its generation expression over the other NEW
/// values. `new` is the tail of a target list, one entry for each column of `target`, in order.
fn expand_generated(target: &TargetTable, new: &mut [TargetEntry]) -> Result<()> {
    let values: Vec<(i16, BoundExpr)> =
        target.columns.iter().zip(new.iter()).map(|(c, e)| (c.attnum, e.expr.clone())).collect();
    for (column, entry) in target.columns.iter().zip(new.iter_mut()) {
        let Some((_, generation)) = &column.generated else { continue };
        entry.expr = generation.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            let ExprKind::Column(c) = &x.kind else { return Ok(x) };
            if c.levels_up != 0 || c.rt_index != 1 {
                return Ok(x);
            }
            if c.attnum == -6 {
                return Ok(BoundExpr::constant(pgarbor_types::Datum::Oid(target.oid), x.ty));
            }
            Ok(values.iter().find(|(a, _)| *a == c.attnum).map(|(_, v)| v.clone()).unwrap_or(x))
        })?;
    }
    Ok(())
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
            .map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() })
            .collect();
        sel.range_table.push(RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(query) },
            alias: "*rule_values*".to_string(),
            columns,
            lateral: false,
            visible: false,
            written_alias: false,
            access: AccessNeeded::default(),
        });
        sel.from.push(FromItem::Range(1));
    }
    let derived = !sel.from.is_empty();
    let first_new = sel.target_list.len();
    for c in &target.columns {
        let expr = match position(c.attnum) {
            Some(i) if derived => {
                let n = i16::try_from(i + 1).map_err(|_| limit_exceeded("too many columns"))?;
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
    if let Some(new) = sel.target_list.get_mut(first_new..) {
        expand_generated(target, new)?;
    }
    Ok(())
}

/// The condition of the rows a rewritten UPDATE or DELETE of `rel` changes: `where_` behind the row security
/// conditions. Where `rel` is a non-`security_barrier` view, those are of `security_barrier` views over it,
/// and PostgreSQL 18.7 loses them; a `security_barrier` view keeps them (bug #17972).
fn with_policies(rel: &Relation, policies: &[BoundExpr], where_: &Option<BoundExpr>) -> Option<BoundExpr> {
    let policies = if rel.kind == RelKind::View && !super::ddl_view::is_security_barrier(rel) { &[] } else { policies };
    policies.iter().chain(where_).cloned().fold(None, |all, q| Some(conjoin(all, q)))
}

fn conjoin(where_: Option<BoundExpr>, extra: BoundExpr) -> BoundExpr {
    match where_ {
        None => extra,
        Some(w) => BoundExpr {
            ty: pgarbor_types::TypeId::BOOL,
            kind: ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![w, extra] })),
            collation: 0,
        },
    }
}

/// Flatten a plain single-table `DELETE -> UPDATE` rule's `*rule_rows*` subquery directly into `u`
/// at range-table index `1`, shifting `u`'s existing range entries by `+1`. This matches PG 18.7's
/// `rewriteHandler.c` range-table order (`base_tbl` before `base_tbl_1` in `updatable_views:3187`,
/// `foo_1` before `foo_2` in `returning:682`) without affecting view/join sources (`returning:710`).
fn try_flatten_update_source(
    u: &mut crate::ir::BoundUpdate,
    source: &Source,
    qual0: Option<&BoundExpr>,
    qual1: Option<&BoundExpr>,
) -> Result<bool> {
    if !source_reads_same_target(source, u.target.oid) {
        return Ok(false);
    }
    let RangeKind::Subquery { query } = &source.entry.kind else { return Ok(false) };
    if !query.ctes.is_empty()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || query.offset.is_some()
        || query.limit_all
        || !query.locking.is_empty()
    {
        return Ok(false);
    }
    let QueryBody::Select(sel) = &query.body else { return Ok(false) };
    let plain = sel.range_table.len() == 1
        && sel.from.len() == 1
        && matches!(sel.from.first(), Some(FromItem::Range(1)))
        && sel.having.is_none()
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, crate::ir::DistinctSpec::None)
        && sel.windows.is_empty()
        && !sel.has_aggs
        && !sel.has_windows
        && !sel.has_target_srfs
        && sel.where_.as_ref().is_none_or(|w| !w.contains_sublink());
    if !plain {
        return Ok(false);
    }
    // Only flatten when every `OLD_MARK`/`NEW_MARK` maps cleanly to a column or NULL (i.e. DELETE).
    let mut can_map = true;
    let mut probe = u.clone();
    super::rule_walk::walk_update(&mut probe, 0, &mut |e, _depth| {
        if let ExprKind::Column(c) = &e.kind
            && (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK)
        {
            let target_list = if c.rt_index == NEW_MARK {
                usize::try_from(source.width).ok().and_then(|w| {
                    usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| sel.target_list.get(w + i))
                })
            } else if c.attnum > 0 {
                usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| sel.target_list.get(i))
            } else {
                None
            };
            let ok = if c.attnum < 0 && c.rt_index == OLD_MARK {
                true
            } else if c.attnum == 0 {
                false
            } else if let Some(tle) = target_list {
                matches!(&tle.expr.kind, ExprKind::Const(pgarbor_types::Datum::Null))
                    || matches!(&tle.expr.kind, ExprKind::Column(tc) if tc.levels_up == 0 && tc.rt_index == 1)
            } else {
                false
            };
            if !ok {
                can_map = false;
                return Ok(true);
            }
        }
        Ok(false)
    })?;
    if !can_map {
        return Ok(false);
    }
    let old_entry = sel.range_table[0].clone();
    let old_where = sel.where_.clone();
    let old_targets = sel.target_list.clone();
    let width = source.width;
    shift_update_rt(u)?;
    u.range_table.insert(0, old_entry);
    u.from.push(FromItem::Range(1));
    if let Some(w) = old_where {
        u.where_ = Some(conjoin(u.where_.take(), w));
    }
    for q in [qual0, qual1].into_iter().flatten() {
        u.where_ = Some(conjoin(u.where_.take(), q.clone()));
    }
    super::rule_walk::walk_update(u, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind
            && (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK)
        {
            if c.attnum < 0 && c.rt_index == OLD_MARK {
                c.rt_index = 1;
                c.levels_up = depth;
                return Ok(false);
            }
            let idx = if c.rt_index == NEW_MARK {
                usize::try_from(width).ok().and_then(|w| usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1)).map(|i| w + i))
            } else {
                usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1))
            };
            if let Some(tle) = idx.and_then(|i| old_targets.get(i)) {
                match &tle.expr.kind {
                    ExprKind::Const(pgarbor_types::Datum::Null) => {
                        *e = BoundExpr::null(e.ty);
                        return Ok(true);
                    }
                    ExprKind::Column(tc) if tc.levels_up == 0 && tc.rt_index == 1 => {
                        c.rt_index = 1;
                        c.attnum = tc.attnum;
                        c.levels_up = depth;
                        return Ok(false);
                    }
                    _ => {}
                }
            }
        }
        Ok(false)
    })?;
    Ok(true)
}

/// Whether `source` (`*rule_rows*`) reads directly from the same base table as an action's target
/// (e.g. `DELETE FROM base_tbl` rewritten by a rule into `UPDATE base_tbl`, matching PG 18.7's alias
/// order where the original scan precedes the action target). Returns `false` for views/subqueries.
fn source_reads_same_target(source: &Source, target_oid: Oid) -> bool {
    let RangeKind::Subquery { query } = &source.entry.kind else { return false };
    let QueryBody::Select(sel) = &query.body else { return false };
    let Some(FromItem::Range(rt)) = sel.from.first() else { return false };
    let Some(entry) = usize::try_from(*rt).ok().and_then(|i| i.checked_sub(1)).and_then(|i| sel.range_table.get(i)) else {
        return false;
    };
    matches!(&entry.kind, RangeKind::Relation { oid, pseudo: None, .. } if *oid == target_oid)
}

/// Shift every range-table index at `u`'s query level by `+1` so `*rule_rows*` can sit at index `1`.
fn shift_update_rt(u: &mut crate::ir::BoundUpdate) -> Result<()> {
    fn shift_from(item: &mut FromItem) -> Result<()> {
        match item {
            FromItem::Range(rt) => {
                *rt = rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
            }
            FromItem::Join(j) => {
                shift_from(&mut j.left)?;
                shift_from(&mut j.right)?;
            }
        }
        Ok(())
    }
    u.target_rt = u.target_rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
    if u.old_rt != 0 {
        u.old_rt = u.old_rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
    }
    if u.new_rt != 0 {
        u.new_rt = u.new_rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
    }
    for item in &mut u.from {
        shift_from(item)?;
    }
    super::rule_walk::walk_update(u, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind {
            if c.levels_up == depth && c.rt_index >= 1 {
                c.rt_index = c.rt_index.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
            }
        }
        Ok(false)
    })
}

/// Join an action with the affected rows, if there are any to join, and apply conditions to it.
fn attach(action: &mut BoundStatement, source: Option<&Source>, quals: [Option<&BoundExpr>; 2]) -> Result<()> {
    if let BoundStatement::Query(q) = action {
        if matches!(q.body, QueryBody::Values(_)) {
            wrap_set_body(q)?;
        }
    }
    let join = |range_table: &mut Vec<RangeEntry>, from: &mut Vec<FromItem>| -> Result<u32> {
        let Some(source) = source else { return Ok(0) };
        range_table.push(source.entry.clone());
        let rt = u32::try_from(range_table.len()).map_err(|_| limit_exceeded("too many range entries"))?;
        from.push(FromItem::Range(rt));
        Ok(rt)
    };
    let filter = |where_: &mut Option<BoundExpr>| {
        for q in quals.into_iter().flatten() {
            *where_ = Some(conjoin(where_.take(), q.clone()));
        }
    };
    let (rt, home) = match action {
        // NOTIFY runs once, whatever the rows and the condition (PG `AddQual` skips it).
        BoundStatement::Notify { .. } => return Ok(()),
        BoundStatement::Update(u) => {
            if let Some(source) = source
                && try_flatten_update_source(u, source, quals[0], quals[1])?
            {
                return Ok(());
            }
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
                // The rows of a wrapped VALUES or set operation read OLD and NEW laterally, so those come first.
                if source.is_some() && s.range_table.first().is_some_and(|r| r.alias == ACTION_VALUES) {
                    s.from.rotate_right(1);
                }
                filter(&mut s.where_);
                s.has_sublinks = true;
                (rt, 0)
            }
            // Only a SELECT is left here: `wrap_set_body` made a VALUES or set operation one.
            _ => return Err(PgError::internal("rule action query without a SELECT body")),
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
            // The rows of a multi-row VALUES read OLD and NEW laterally, so those come first.
            if source.is_some() && s.range_table.first().is_some_and(|r| r.alias == ACTION_VALUES) {
                s.from.rotate_right(1);
            }
            filter(&mut s.where_);
            s.has_sublinks = true;
            (rt, 1)
        }
        _ => return Err(unsupported("this rule action")),
    };
    source.map_or(Ok(()), |source| source.resolve(action, rt, home))
}

/// Make a VALUES rule action a SELECT over one lateral subquery, so that it can read the affected rows
/// as an action's OLD and NEW do. PG keeps such an action a query too; its rows are discarded, and only
/// its evaluation has effects. A set-operation action is never joined (see `rewrite_one`).
fn wrap_set_body(q: &mut BoundQuery) -> Result<()> {
    if !q.ctes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() {
        return Err(unsupported("a VALUES or set operation rule action with WITH, ORDER BY, LIMIT or OFFSET"));
    }
    let mut sel = BoundSelect::empty();
    let mut columns = Vec::new();
    for (n, c) in (1i16..).zip(&q.output) {
        sel.target_list.push(output(BoundExpr::column(0, 1, n, c.ty), c.name.clone()));
        columns.push(RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() });
    }
    let output = q.output.clone();
    let body = std::mem::replace(&mut q.body, QueryBody::Select(Box::new(BoundSelect::empty())));
    sel.range_table.push(RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(query_of(body, output)) },
        alias: ACTION_VALUES.to_string(),
        columns,
        lateral: true,
        visible: false,
        written_alias: false,
        access: AccessNeeded::default(),
    });
    sel.from.push(FromItem::Range(1));
    q.body = QueryBody::Select(Box::new(sel));
    Ok(())
}

/// Turn a single-row `VALUES` / `DEFAULT VALUES` insert into `INSERT ... SELECT`, which can join.
fn as_query_source(ins: &mut BoundInsert) -> Result<()> {
    let mut sel = BoundSelect::empty();
    match &ins.source {
        InsertSource::Query(_) => return Ok(()),
        InsertSource::Values(rows) if rows.len() > 1 => {
            let types = ins
                .columns
                .iter()
                .map(|a| ins.target.column(*a).map(|c| c.ty).ok_or_else(|| PgError::internal("INSERT column out of range")))
                .collect::<Result<Vec<_>>>()?;
            let rows = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .zip(ins.columns.iter().zip(&types))
                        .map(|(e, (a, ty))| match e.kind {
                            ExprKind::SetToDefault { .. } => column_default(&ins.target, *a, *ty),
                            _ => e.clone(),
                        })
                        .collect()
                })
                .collect();
            let mut columns = Vec::new();
            for (n, (ty, a)) in (1i16..).zip(types.iter().zip(&ins.columns)) {
                let name = ins.target.column(*a).map_or_else(String::new, |c| c.name.clone());
                sel.target_list.push(output(BoundExpr::column(0, 1, n, *ty), name.clone()));
                columns.push(RangeColumn { name, ty: *ty, dropped: false, mark: Default::default() });
            }
            let output = types.iter().map(|t| OutputColumn { name: "column".into(), ty: *t, origin: None }).collect();
            let values = query_of(QueryBody::Values(BoundValues { types, rows }), output);
            sel.range_table.push(RangeEntry {
                kind: RangeKind::Subquery { query: Box::new(values) },
                alias: ACTION_VALUES.to_string(),
                columns,
                lateral: true,
                visible: false,
                written_alias: false,
                access: AccessNeeded::default(),
            });
            sel.from.push(FromItem::Range(1));
        }
        InsertSource::Values(rows) => {
            let Some(row) = rows.first() else {
                return Err(PgError::internal("INSERT VALUES without a row"));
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
            // An identity column GENERATED ALWAYS takes its value from its sequence, as PG's DEFAULT VALUES
            // leaves it out of the column list; naming it would be a non-DEFAULT value.
            for c in ins.target.columns.iter().filter(|c| {
                !c.dropped && c.generated.is_none() && !matches!(c.identity, Some(IdentityKind::Always))
            }) {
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
pub(super) fn deepen(mut expr: BoundExpr, by: u32) -> Result<BoundExpr> {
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
        collation: 0,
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
                            if c.attnum == 0 {
                                let new = c.rt_index == NEW_MARK;
                                e.kind = ExprKind::Row(Box::new(source.whole_row(new, 1, depth)?));
                                return Ok(true);
                            }
                            if c.attnum < 0 {
                                c.attnum = source.system_column(c.attnum)?;
                            } else if c.rt_index == NEW_MARK {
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
                        if let Some(t) = &target {
                            if let Some(generated) = new_generated(t, attnum, target_rt, &assignments, depth)? {
                                *e = generated;
                                return Ok(true);
                            }
                        }
                        let value = assignments.iter().find(|a| a.targets.iter().any(|t| t.attnum == attnum));
                        if let Some(a) = value {
                            let value = assigned_value(a, attnum).ok_or_else(set_together_error)?;
                            let replacement = match (&value.kind, &target) {
                                (ExprKind::SetToDefault { .. }, Some(t)) => column_default(t, attnum, e.ty),
                                _ => value.clone(),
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
        if let ExprKind::Column(c) = &mut e.kind {
            if c.levels_up == depth && c.rt_index == target_rt {
                c.rt_index = version_rt;
            }
        }
        Ok(false)
    })?;
    let is_update = matches!(action, BoundStatement::Update(_));
    let plain = matches!(&expr.kind, ExprKind::Column(c) if c.levels_up == 0 && (c.rt_index == version_rt || is_update));
    Ok(if plain { expr } else { null_unless_row(expr, version_rt) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::model::relation::ViewDef;
    use pgarbor_catalog::model::{Persistence, ReplicaIdentity, StoredExpr};
    use pgarbor_types::TypeId;

    fn view_rel(options: Vec<String>) -> Relation {
        Relation {
            oid: 20001,
            namespace: 2200,
            name: "v1".to_string(),
            kind: RelKind::View,
            owner: 10,
            persistence: Persistence::Permanent,
            on_commit: Default::default(),
            columns: Vec::new(),
            filenode: 0,
            rowtype: 20002,
            array_type: 0,
            array_type_name: None,
            options,
            acl: None,
            replica_identity: ReplicaIdentity::Nothing,
            row_security: false,
            force_row_security: false,
            view: Some(ViewDef {
                query: StoredExpr::new("SELECT 1"),
                check_option: None,
                populated: true,
            }),
            partition_key: None,
            partition_of: None,
            detach_pending: false,
            inherits: Vec::new(),
            of_type: None,
            access_method: 0,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            toast: None,
            had_subclass: false,
            had_index: false,
            tablespace: 0,
            system_acls: Vec::new(),
            had_trigger: false,
        }
    }

    #[test]
    fn with_policies_keeps_outer_barrier_only_for_barrier_view() {
        let policy = BoundExpr::bool_const(true);
        let plain = view_rel(Vec::new());
        assert!(with_policies(&plain, std::slice::from_ref(&policy), &None).is_none());

        let barrier = view_rel(vec!["security_barrier=true".to_string()]);
        assert_eq!(with_policies(&barrier, std::slice::from_ref(&policy), &None), Some(policy));
    }

    #[test]
    fn push_policies_into_view_pushes_bare_exists_sublink() {
        let mut sel = BoundSelect::empty();
        sel.target_list.push(TargetEntry {
            expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
            name: "a".to_string(),
            junk: false,
            origin: None,
        });
        let mut query = query_of(
            QueryBody::Select(Box::new(sel)),
            vec![OutputColumn { name: "a".to_string(), ty: TypeId::INT4, origin: None }],
        );
        let sub_sel = BoundSelect {
            target_list: vec![TargetEntry {
                expr: BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4),
                name: "?column?".to_string(),
                junk: false,
                origin: None,
            }],
            ..BoundSelect::empty()
        };
        let exists = BoundExpr::new(
            ExprKind::SubLink(Box::new(crate::ir::SubLink {
                kind: crate::ir::SubLinkKind::Exists,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: std::sync::Arc::new(query_of(
                    QueryBody::Select(Box::new(sub_sel)),
                    vec![OutputColumn { name: "?column?".to_string(), ty: TypeId::INT4, origin: None }],
                )),
            })),
            TypeId::BOOL,
        );
        let remaining = push_policies_into_view(&mut query, 1, std::slice::from_ref(&exists)).unwrap();
        assert!(remaining.is_empty());
        let QueryBody::Select(sel) = &query.body else { panic!("expected select") };
        assert!(sel.has_sublinks);
        assert_eq!(sel.where_, Some(exists));
    }

    #[test]
    fn try_flatten_update_source_places_old_before_target() {
        let mut rel_entry = RangeEntry {
            kind: RangeKind::Relation {
                oid: 42,
                schema: "public".to_string(),
                name: "base_tbl".to_string(),
                rel_kind: RelKind::Table,
                pseudo: None,
                sample: None,
                only: false,
            },
            alias: "base_tbl".to_string(),
            columns: vec![RangeColumn {
                name: "id".to_string(),
                ty: TypeId::INT4,
                dropped: false,
                mark: Default::default(),
            }],
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        };
        let mut src_sel = BoundSelect::empty();
        src_sel.range_table = vec![rel_entry.clone()];
        src_sel.from = vec![FromItem::Range(1)];
        src_sel.target_list = vec![
            output(BoundExpr::column(0, 1, 1, TypeId::INT4), "old.id".to_string()),
            output(BoundExpr::null(TypeId::INT4), "new.id".to_string()),
        ];
        src_sel.where_ = Some(BoundExpr::bool_const(true));
        let src_query = query_of(
            QueryBody::Select(Box::new(src_sel)),
            vec![
                OutputColumn { name: "old.id".to_string(), ty: TypeId::INT4, origin: None },
                OutputColumn { name: "new.id".to_string(), ty: TypeId::INT4, origin: None },
            ],
        );
        let source = Source {
            entry: RangeEntry {
                kind: RangeKind::Subquery { query: Box::new(src_query) },
                alias: crate::ir::RULE_ROWS_ALIAS.to_string(),
                columns: vec![
                    RangeColumn { name: "old.id".to_string(), ty: TypeId::INT4, dropped: false, mark: Default::default() },
                    RangeColumn { name: "new.id".to_string(), ty: TypeId::INT4, dropped: false, mark: Default::default() },
                ],
                lateral: false,
                visible: false,
                written_alias: false,
                access: AccessNeeded::default(),
            },
            width: 1,
            dropped: vec![false],
            set_together: Vec::new(),
            target_rt: Some(1),
            system: Vec::new(),
        };
        assert!(source_reads_same_target(&source, 42));
        assert!(!source_reads_same_target(&source, 99));

        rel_entry.visible = true;
        let mut upd = crate::ir::BoundUpdate {
            target: TargetTable {
                oid: 42,
                namespace: 2200,
                schema: "public".to_string(),
                name: "base_tbl".to_string(),
                kind: RelKind::Table,
                columns: Vec::new(),
                checks: Vec::new(),
                wco: Vec::new(),
                check_as: None,
                requires: Vec::new(),
            },
            target_rt: 1,
            range_table: vec![rel_entry],
            ctes: Vec::new(),
            from: Vec::new(),
            assignments: Vec::new(),
            policies: Vec::new(),
            where_: Some(BoundExpr::column(0, OLD_MARK, 1, TypeId::INT4)),
            returning: Vec::new(),
            old_rt: 0,
            new_rt: 0,
        };
        assert!(try_flatten_update_source(&mut upd, &source, None, None).unwrap());
        assert_eq!(upd.target_rt, 2);
        assert_eq!(upd.range_table.len(), 2);
        assert_eq!(upd.from, vec![FromItem::Range(1)]);
    }
}
