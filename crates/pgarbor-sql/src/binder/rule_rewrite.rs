//! Query rewriting by the rules of a data-modifying statement's target (PG `rewriteHandler.c`
//! `RewriteQuery` and `rewriteManip.c`).
//!
//! PG merges the statement's range table into every action. Here the statement becomes a derived table
//! with one row per affected row, holding the OLD columns followed by the NEW columns; each action
//! joins it and reads OLD and NEW from it.
use pgarbor_catalog::model::{acl_mode, RelKind, Relation, Rule, TriggerEvent, TriggerTiming};
use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::context::Binder;
use super::view_dml::ViewInfo;
use super::target_table::DmlKind;
use crate::ir::{
    BoundCte, BoundRewritten, BoundStatement, RangeEntry, RangeKind, RulePrivilege, TargetTable,
};

/// Placeholders for the OLD / NEW level while a condition or action is restructured.
const OLD_MARK: u32 = u32::MAX - 1;
const NEW_MARK: u32 = u32::MAX;

/// Range alias of the rows of a multi-row VALUES action.
const ACTION_VALUES: &str = "*rule_action_values*";

fn unsupported(what: &str) -> PgError { PgError::unimplemented("SQL-28", what) }

#[path = "rule_rewrite_attach.rs"]
mod attach_mod;
#[path = "rule_rewrite_exec.rs"]
mod exec_mod;
#[path = "rule_rewrite_source.rs"]
mod source_mod;

pub(super) use attach_mod::deepen;
use exec_mod::rewrite_one;
pub(super) use source_mod::query_of;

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

pub(super) type Queries = (Vec<BoundStatement>, Option<usize>);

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

#[cfg(test)]
#[path = "rule_rewrite_tests.rs"]
mod tests;
