//! CREATE / ALTER / DROP TRIGGER and COMMENT ON TRIGGER binding (amendment triggers-01). PG reference:
//! `commands/trigger.c` (`CreateTriggerFiringOn`, `RangeVarCallbackForRenameTrigger`).
//!
//! Everything a statement can be refused for without looking at the table's other triggers is checked
//! here, in PostgreSQL's order; `CatalogTxn::create_trigger` checks the rest.
//!
//! A WHEN condition is stored as text over two rows named `old` and `new`, and bound again as a
//! [`TableExpr`](super::scope::ScopeKind::TableExpr) scope with `old` as range entry 1 and `new` as 2.
use pgarbor_catalog::acl::{effective_acl, has_privilege, AclObject, RoleGraph};
use pgarbor_catalog::ddl::ext_spec::{ExtDdl, ExtObjRef, QName};
use pgarbor_catalog::ddl::trigger::{trigger_missing, TriggerSpec};
use pgarbor_catalog::model::{acl_mode, RelKind, Relation, Trigger, TriggerEvent, TriggerTiming};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{errors, CatalogEnv, ObjClass, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{oids, Datum, TypeId};
use sqlparser::ast::{Expr, Ident, ObjectName};

use super::coerce::coerce_to_boolean;
use super::context::{Binder, ExprCtx};
use super::ddl_policy::{check_relation_database, named_relation};
use super::expr::{bind_arg, bind_expr};
use super::stored::{
    collect_dependencies, store_expr_as, virtual_generation_exprs, with_transition_scope, NEW_ROW, OLD_ROW,
};
use super::scope::{system_attnum, NsColumn};
use super::types::check_database;
use crate::deparse::expr::deparse_expr;
use crate::deparse::{ColumnNamer, DeparseCtx, DeparseOptions};
use crate::diag::ExprClause;
use crate::ir::{BoundExpr, BoundStatement, ColumnRef, ExprKind, OuterRef, RowExpr, TriggerCommand};
use crate::parser::parse_expr_text;
use crate::trigger_stmt::{CreateTrigger, Transition, TriggerStmt};

const INVALID_DEFINITION: SqlState = SqlState::INVALID_OBJECT_DEFINITION;
const NOT_SUPPORTED: SqlState = SqlState::FEATURE_NOT_SUPPORTED;

/// Bind any trigger statement.
pub fn bind_trigger_statement(b: &mut Binder, stmt: &TriggerStmt) -> Result<BoundStatement> {
    let command = match stmt {
        TriggerStmt::Create(t) => TriggerCommand::Create(Box::new(bind_create(b, t)?)),
        TriggerStmt::Rename { name, table, new_name } => {
            let relation = relation_for_rename(b, table)?;
            TriggerCommand::Rename { relation, name: b.ident(name), new_name: b.ident(new_name) }
        }
        TriggerStmt::DependsOnExtension { name, table, extension, remove } => {
            let relation = found(b, table)?;
            existing_trigger(b, relation, name)?;
            require_relation_owner(b, relation)?;
            let q = b.qual(table)?;
            let object = ExtObjRef::Trigger { name: b.ident(name), table: QName { schema: q.schema, name: q.name } };
            let extension = b.ident(extension);
            let ddl = ExtDdl::DependsOnExtension { object, no: *remove, extension, tag: "ALTER TRIGGER" };
            return Ok(BoundStatement::Ext(Box::new(ddl)));
        }
        TriggerStmt::Drop { if_exists, name, table, cascade } => {
            let Some(relation) = named_relation(b, table, *if_exists)? else {
                return Ok(BoundStatement::Noop {
                    tag: "DROP TRIGGER".to_string(),
                    notices: std::mem::take(&mut b.notices),
                });
            };
            TriggerCommand::Drop { relation, name: b.ident(name), if_exists: *if_exists, cascade: *cascade }
        }
        TriggerStmt::Comment { name, table, comment } => {
            let relation = found(b, table)?;
            let addr = existing_trigger(b, relation, name)?;
            let text = comment.clone().filter(|t| !t.is_empty());
            return Ok(BoundStatement::Comment { addr, text });
        }
    };
    Ok(BoundStatement::Trigger(command))
}

fn found(b: &mut Binder, table: &ObjectName) -> Result<Oid> {
    named_relation(b, table, false)?.ok_or_else(|| PgError::internal("trigger relation missing"))
}

fn relation(env: &CatalogEnv, oid: Oid) -> Result<&Relation> {
    env.snapshot().relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))
}

fn existing_trigger(b: &mut Binder, relation_oid: Oid, name: &Ident) -> Result<ObjectAddress> {
    let name = b.ident(name);
    let snap = b.env.snapshot();
    match snap.trigger_by_name(relation_oid, &name) {
        Some(t) => Ok(ObjectAddress::new(ObjClass::Trigger, t.oid)),
        None => Err(trigger_missing(&name, &relation(b.env, relation_oid)?.name)),
    }
}

fn require_relation_owner(b: &Binder, oid: Oid) -> Result<()> {
    let rel = relation(b.env, oid)?;
    let graph = RoleGraph::build(b.env.snapshot(), b.env.database())?;
    if graph.has_privs_of_role(b.env.current_user(), rel.owner)? {
        Ok(())
    } else {
        Err(errors::must_be_owner("relation", &rel.name))
    }
}

/// `This operation is not supported for %s.` (PG `errdetail_relkind_not_supported`).
pub(super) fn relkind_plural(kind: &RelKind) -> &'static str {
    match kind {
        RelKind::Table => "tables",
        RelKind::Index => "indexes",
        RelKind::Sequence => "sequences",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::PartitionedTable => "partitioned tables",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Toast => "TOAST tables",
    }
}

fn cannot_have_triggers(name: &str, kind: &RelKind) -> PgError {
    errors::operation_not_supported_for(&format!("relation \"{name}\" cannot have triggers"), relkind_plural(kind))
}

/// PG `RangeVarCallbackForRenameTrigger`.
fn relation_for_rename(b: &mut Binder, table: &ObjectName) -> Result<Oid> {
    let qn = b.qual(table)?;
    check_relation_database(b, &qn)?;
    let kind = match b.env.resolve_class(qn.schema.as_deref(), &qn.name)? {
        ClassRef::Relation(oid) => {
            let rel = relation(b.env, oid)?;
            if matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable | RelKind::View | RelKind::ForeignTable) {
                if rel.is_virtual() {
                    return Err(errors::system_catalog_permission(&rel.name));
                }
                return Ok(oid);
            }
            rel.kind
        }
        ClassRef::Index(oid) => match b.env.snapshot().index(oid) {
            Some(i) if relation(b.env, i.table)?.kind == RelKind::PartitionedTable => RelKind::PartitionedIndex,
            _ => RelKind::Index,
        },
        ClassRef::SystemIndex(_) => RelKind::Index,
        ClassRef::Sequence(_) => RelKind::Sequence,
    };
    Err(cannot_have_triggers(&qn.name, &kind))
}

/// PG `CreateTriggerFiringOn` down to the checks on the trigger function.
fn bind_create(b: &mut Binder, t: &CreateTrigger) -> Result<TriggerSpec> {
    let relation_oid = match trigger_target(b, &t.table)? {
        Ok(oid) => oid,
        Err(kind) => return Err(cannot_have_triggers(&b.qual(&t.table)?.name, &kind)),
    };
    let env = b.env;
    let rel = relation(env, relation_oid)?;
    check_target(rel, t)?;
    if rel.is_virtual() {
        return Err(errors::system_catalog_permission(&rel.name));
    }
    let from = t.constraint.as_ref().and_then(|c| c.from.as_ref());
    let constraint_relation = from.map(|n| found(b, n)).transpose()?.unwrap_or(0);
    require_trigger_privilege(env, rel)?;
    if constraint_relation != 0 {
        require_trigger_privilege(env, relation(env, constraint_relation)?)?;
    }
    if t.row && t.events.contains(&TriggerEvent::Truncate) {
        return Err(PgError::new(NOT_SUPPORTED, "TRUNCATE FOR EACH ROW triggers are not supported"));
    }
    if t.timing == TriggerTiming::InsteadOf {
        let refused = if !t.row {
            Some("must be FOR EACH ROW")
        } else if t.when.is_some() {
            Some("cannot have WHEN conditions")
        } else if !t.columns.is_empty() {
            Some("cannot have column lists")
        } else {
            None
        };
        if let Some(what) = refused {
            return Err(PgError::new(NOT_SUPPORTED, format!("INSTEAD OF triggers {what}")));
        }
    }
    let (old_table, new_table) = transition_tables(b, rel, t)?;
    let when = t.when.as_ref().map(|w| bind_when(b, rel, t, w)).transpose()?;
    let function = trigger_function(b, &t.function, pgarbor_types::oids::TRIGGER, "trigger")?;
    let constraint = t.constraint.as_ref();
    let mut events = t.events.clone();
    events.sort();
    Ok(TriggerSpec {
        trigger: Trigger {
            oid: 0,
            relation: relation_oid,
            function,
            name: b.ident(&t.name),
            events,
            timing: t.timing,
            row: t.row,
            columns: Vec::new(),
            args: t.args.clone(),
            when,
            old_table,
            new_table,
            constraint: 0,
            constraint_relation,
            deferrable: constraint.is_some_and(|c| c.deferrable),
            initially_deferred: constraint.is_some_and(|c| c.initially_deferred),
            enabled: Default::default(),
            parent: 0,
        },
        columns: t.columns.iter().map(|c| b.ident(c)).collect(),
        constraint_trigger: constraint.is_some(),
        or_replace: t.or_replace,
    })
}

/// The relation, or the kind of a relation that opens but is not stored as one (a sequence).
fn trigger_target(b: &mut Binder, table: &ObjectName) -> Result<std::result::Result<Oid, RelKind>> {
    let qn = b.qual(table)?;
    check_relation_database(b, &qn)?;
    if let Some(ClassRef::Sequence(_)) = b.env.lookup_class(qn.schema.as_deref(), &qn.name)? {
        return Ok(Err(RelKind::Sequence));
    }
    found(b, table).map(Ok)
}

fn check_target(rel: &Relation, t: &CreateTrigger) -> Result<()> {
    let wrong = |what: &str, detail: &str| {
        Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is a {what}", rel.name)).with_detail(detail))
    };
    match rel.kind {
        RelKind::Table | RelKind::PartitionedTable if t.timing == TriggerTiming::InsteadOf => {
            wrong("table", "Tables cannot have INSTEAD OF triggers.")
        }
        RelKind::PartitionedTable if t.row && !t.transitions.is_empty() => Err(PgError::new(
            NOT_SUPPORTED,
            format!("\"{}\" is a partitioned table", rel.name),
        )
        .with_detail("ROW triggers with transition tables are not supported on partitioned tables.")),
        RelKind::Table | RelKind::PartitionedTable => Ok(()),
        RelKind::View if t.timing != TriggerTiming::InsteadOf && t.row => {
            wrong("view", "Views cannot have row-level BEFORE or AFTER triggers.")
        }
        RelKind::View if t.events.contains(&TriggerEvent::Truncate) => {
            wrong("view", "Views cannot have TRUNCATE triggers.")
        }
        RelKind::View => Ok(()),
        // PG `CreateTrigger`: row and statement BEFORE/AFTER triggers only, no constraint triggers,
        // and no transition tables.
        RelKind::ForeignTable => {
            if t.timing == TriggerTiming::InsteadOf {
                return wrong("foreign table", "Foreign tables cannot have INSTEAD OF triggers.");
            }
            if t.constraint.is_some() {
                return wrong("foreign table", "Foreign tables cannot have constraint triggers.");
            }
            if !t.transitions.is_empty() {
                return wrong("foreign table", "Triggers on foreign tables cannot have transition tables.");
            }
            Ok(())
        }
        ref other => Err(cannot_have_triggers(&rel.name, other)),
    }
}

fn require_trigger_privilege(env: &CatalogEnv, rel: &Relation) -> Result<()> {
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let acl = effective_acl(AclObject::Table, rel.owner, rel.acl.as_ref())?;
    if has_privilege(&graph, env.current_user(), rel.owner, &acl, acl_mode::TRIGGER)? {
        return Ok(());
    }
    let word = if rel.kind == RelKind::View { "view" } else { "table" };
    Err(errors::permission_denied_for(word, &rel.name))
}

/// The names given to the old and new transition tables.
fn transition_tables(b: &mut Binder, rel: &Relation, t: &CreateTrigger) -> Result<(Option<String>, Option<String>)> {
    let invalid = |m: &str| Err(PgError::new(INVALID_DEFINITION, m));
    let unsupported = |m: &str| Err(PgError::new(NOT_SUPPORTED, m));
    let (mut old_table, mut new_table) = (None, None);
    for Transition { new, table, name } in &t.transitions {
        if !*table {
            return Err(PgError::new(NOT_SUPPORTED, "ROW variable naming in the REFERENCING clause is not supported")
                .with_hint("Use OLD TABLE or NEW TABLE for naming transition tables."));
        }
        if rel.kind == RelKind::View {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is a view", rel.name))
                .with_detail("Triggers on views cannot have transition tables."));
        }
        if t.row && rel.partition_of.is_some() {
            return unsupported("ROW triggers with transition tables are not supported on partitions");
        }
        if t.row && !rel.inherits.is_empty() {
            return unsupported("ROW triggers with transition tables are not supported on inheritance children");
        }
        if t.timing != TriggerTiming::After {
            return invalid("transition table name can only be specified for an AFTER trigger");
        }
        if t.events.contains(&TriggerEvent::Truncate) {
            return unsupported("TRUNCATE triggers with transition tables are not supported");
        }
        if t.events.len() > 1 {
            return unsupported("transition tables cannot be specified for triggers with more than one event");
        }
        if !t.columns.is_empty() {
            return unsupported("transition tables cannot be specified for triggers with column lists");
        }
        let (slot, word, other_event, allowed) = if *new {
            (&mut new_table, "NEW", TriggerEvent::Insert, "an INSERT or UPDATE")
        } else {
            (&mut old_table, "OLD", TriggerEvent::Delete, "a DELETE or UPDATE")
        };
        if !t.events.contains(&other_event) && !t.events.contains(&TriggerEvent::Update) {
            return invalid(&format!("{word} TABLE can only be specified for {allowed} trigger"));
        }
        if slot.is_some() {
            return invalid(&format!("{word} TABLE cannot be specified multiple times"));
        }
        *slot = Some(b.ident(name));
    }
    if old_table.is_some() && old_table == new_table {
        return invalid("OLD TABLE name and NEW TABLE name cannot be the same");
    }
    Ok((old_table, new_table))
}

/// A function without arguments that returns the pseudo-type `returns`, which the user may execute.
pub(super) fn trigger_function(b: &mut Binder, name: &ObjectName, returns: Oid, type_name: &str) -> Result<Oid> {
    let qn = b.qual(name)?;
    check_database(b, &qn)?;
    let shown = qn.schema.iter().chain(std::iter::once(&qn.name)).cloned().collect::<Vec<_>>().join(".");
    let env = b.env;
    let function = env
        .function_candidates(qn.schema.as_deref(), &qn.name)?
        .into_iter()
        .filter(|f| f.arg_types.is_empty() && f.kind != pgarbor_types::catalog_data::ProcKind::Procedure)
        .min_by_key(|f| f.path_pos)
        .ok_or_else(|| errors::function_does_not_exist(&format!("{shown}()")))?;
    if let Some(f) = env.snapshot().function(function.oid) {
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        let acl = effective_acl(AclObject::Function, f.owner, f.acl.as_ref())?;
        if returns == pgarbor_types::oids::TRIGGER
            && !has_privilege(&graph, env.current_user(), f.owner, &acl, acl_mode::EXECUTE)?
        {
            return Err(errors::permission_denied_for("function", &shown));
        }
    }
    if function.ret != returns {
        return Err(PgError::new(INVALID_DEFINITION, format!("function {shown} must return type {type_name}")));
    }
    Ok(function.oid)
}

// ---------------------------------------------------------------------------------------------
// WHEN conditions
// ---------------------------------------------------------------------------------------------

fn when_context() -> ExprCtx {
    ExprCtx {
        clause: ExprClause::TriggerWhen,
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: false,
        columns_ok: true,
    }
}

fn bind_when(b: &mut Binder, rel: &Relation, t: &CreateTrigger, condition: &Expr) -> Result<StoredExpr> {
    let bound = with_transition_scope(b, rel, None, |b| {
        // They resolve here so that `check_when_variable` can tell which ones the trigger may use.
        for item in b.scope_mut()?.namespace.iter_mut() {
            let Some(rt) = item.rt_index else { continue };
            for (name, ty) in [("ctid", oids::TID), ("xmin", oids::XID), ("cmin", oids::CID), ("xmax", oids::XID), ("cmax", oids::CID)] {
                let Some(attnum) = system_attnum(name) else { continue };
                let expr = BoundExpr::column(0, rt, attnum, TypeId::of(ty));
                item.columns.push(NsColumn { name: name.to_string(), expr, dropped: false, hidden_from_star: true });
            }
        }
        let arg = bind_arg(b, condition, when_context())?;
        coerce_to_boolean(b, &arg, "WHEN")
    })?;
    let mut columns = Vec::new();
    bound.collect_columns(0, &mut columns);
    for c in &columns {
        check_when_variable(rel, t, c).map_err(|mut e| {
            e.position = Some(c.pos).filter(|p| *p != 0);
            e
        })?;
    }
    store_condition(b, rel, &bound, &column_names(rel))
}

/// PG 18.7 `trigger.c:626` allows system columns on `OLD` and non-`BEFORE` `NEW` rows;
/// `bind_trigger_condition` only exposes `tableoid`, so the other heap system columns return SQL-28.
fn check_system_column(c: &ColumnRef) -> Result<()> {
    match ["ctid", "xmin", "cmin", "xmax", "cmax"].iter().find(|n| system_attnum(n) == Some(c.attnum)) {
        Some(name) => Err(PgError::unimplemented("SQL-28", format!("system column \"{name}\" in a trigger's WHEN condition"))),
        None => Ok(()),
    }
}

/// Checks a `WHEN` variable against PG 18.7 `commands/trigger.c:616-663`.
fn check_when_variable(rel: &Relation, t: &CreateTrigger, c: &ColumnRef) -> Result<()> {
    let invalid = |m: &str| Err(PgError::new(INVALID_DEFINITION, m));
    if !t.row {
        return invalid("statement trigger's WHEN condition cannot reference column values");
    }
    if c.rt_index == OLD_ROW {
        if t.events.contains(&TriggerEvent::Insert) {
            return invalid("INSERT trigger's WHEN condition cannot reference OLD values");
        }
        return check_system_column(c);
    }
    if t.events.contains(&TriggerEvent::Delete) {
        return invalid("DELETE trigger's WHEN condition cannot reference NEW values");
    }
    if t.timing != TriggerTiming::Before {
        return check_system_column(c);
    }
    // PG 18.7 `trigger.c:639-643` raises 0A000 here.
    if c.attnum < 0 {
        return Err(PgError::new(NOT_SUPPORTED, "BEFORE trigger's WHEN condition cannot reference NEW system columns"));
    }
    let generated = "BEFORE trigger's WHEN condition cannot reference NEW generated columns";
    if c.attnum == 0 && rel.columns.iter().any(|c| !c.dropped && c.generated.is_some()) {
        return Err(PgError::new(INVALID_DEFINITION, generated)
            .with_detail("A whole-row reference is used and the table contains generated columns."));
    }
    match rel.column(c.attnum) {
        Some(col) if col.generated.is_some() => Err(PgError::new(INVALID_DEFINITION, generated)
            .with_detail(format!("Column \"{}\" is a generated column.", col.name))),
        _ => Ok(()),
    }
}

fn column_names(rel: &Relation) -> Vec<String> {
    rel.columns.iter().map(|c| c.name.clone()).collect()
}

/// Prints `old.x` and `new.x`.
struct ConditionNamer<'a> {
    names: &'a [String],
}

impl ColumnNamer for ConditionNamer<'_> {
    fn column(&self, col: &ColumnRef) -> Option<String> {
        let row = match (col.levels_up, col.rt_index) {
            (0, OLD_ROW) => "old",
            (0, NEW_ROW) => "new",
            _ => return None,
        };
        let column = match col.attnum {
            0 => "*".to_string(),
            n if n < 0 => super::scope::system_name(n)?.to_string(),
            n => quote_identifier(self.names.get(usize::try_from(n).ok()?.checked_sub(1)?)?).ok()?,
        };
        Some(format!("{row}.{column}"))
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
        None
    }
}

fn store_condition(b: &Binder, rel: &Relation, bound: &BoundExpr, names: &[String]) -> Result<StoredExpr> {
    super::type_usage::require(b.env, bound)?;
    // Both rows are rows of the one table, which is what the dependencies are about.
    let one_row = bound.clone().transform(&mut |mut e: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Column(c) = &mut e.kind {
            c.rt_index = OLD_ROW;
        }
        Ok(e)
    })?;
    let depends_on = collect_dependencies(b, &one_row, Some(rel.oid))?;
    Ok(StoredExpr { depends_on, ..store_expr_as(b, bound, None, &ConditionNamer { names })? })
}

/// Bind stored WHEN text and print it again with the catalog's current names, as `env` sees them.
/// `renamed` is the old name of a column the text still uses.
pub(crate) fn reprint_condition(
    b: &mut Binder,
    env: &CatalogEnv,
    sql: &str,
    rel: &Relation,
    renamed: Option<(i16, &str)>,
    opts: DeparseOptions,
) -> Result<String> {
    let ast = parse_expr_text(sql)?;
    let bound = b.in_stored_text(|b| with_transition_scope(b, rel, renamed, |b| bind_expr(b, &ast, when_context())))?;
    let names = column_names(rel);
    let namer = ConditionNamer { names: &names };
    deparse_expr(&DeparseCtx { env, catalog: env, namer: &namer, opts, io: &pgarbor_types::IoConfig::default() }, &bound)
}

/// Bind stored WHEN text for evaluation. The result reads one input row: the columns of the old row,
/// then those of the new row, both in attnum order.
pub fn bind_trigger_condition(b: &mut Binder, stored: &StoredExpr, rel_oid: Oid) -> Result<BoundExpr> {
    let env = b.env;
    let rel = relation(env, rel_oid)?;
    let ast = parse_expr_text(&stored.sql)?;
    let bound = {
        let _names = env.enter_stored(&stored.sql, &stored.depends_on);
        let _casts = env.enter_stored_casts(stored);
        b.in_stored_text(|b| with_transition_scope(b, rel, None, |b| bind_expr(b, &ast, when_context())))?
    };
    let width = rel.columns.len();
    // Triggers get no value for a VIRTUAL column, so a condition computes it from the row.
    let generated = virtual_generation_exprs(b, rel_oid, OLD_ROW)?;
    let slot = |row: u32, column: usize| if row == NEW_ROW { width + column } else { column };
    let read = |row: u32, column: usize| -> Result<BoundExpr> {
        if let Some((_, e)) = generated.iter().find(|(at, _)| *at == column) {
            return e.clone().transform(&mut |e: BoundExpr| match &e.kind {
                ExprKind::Column(c) if c.attnum > 0 => {
                    Ok(BoundExpr::input_ref(slot(row, c.attnum as usize - 1) as u32, e.ty))
                }
                ExprKind::Column(c) if c.attnum < 0 => Ok(BoundExpr::constant(Datum::Oid(rel_oid), e.ty)),
                _ => Ok(e),
            });
        }
        let ty = rel.columns.get(column).map(|c| c.type_id).ok_or_else(|| PgError::internal("trigger condition column"))?;
        Ok(BoundExpr::input_ref(slot(row, column) as u32, ty))
    };
    bound.transform(&mut |e: BoundExpr| {
        let ExprKind::Column(c) = &e.kind else { return Ok(e) };
        match c.attnum {
            0 => {
                let args = (0..width).map(|i| read(c.rt_index, i)).collect::<Result<Vec<_>>>()?;
                Ok(BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names: column_names(rel), explicit_cast: false, join_alias: None, version: None })), e.ty))
            }
            n if n > 0 => read(c.rt_index, n as usize - 1),
            _ => Ok(BoundExpr::constant(Datum::Oid(rel_oid), e.ty)),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::ddl::spec::OnCommitAction;
    use pgarbor_catalog::model::{Persistence, ReplicaIdentity};

    fn dummy_rel() -> Relation {
        Relation {
            oid: 16384,
            name: "t".into(),
            namespace: 2200,
            kind: RelKind::Table,
            owner: 10,
            persistence: Persistence::Permanent,
            on_commit: OnCommitAction::PreserveRows,
            columns: Vec::new(),
            filenode: 0,
            rowtype: 0,
            array_type: 0,
            array_type_name: None,
            options: Vec::new(),
            acl: None,
            replica_identity: ReplicaIdentity::Default,
            row_security: false,
            force_row_security: false,
            view: None,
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

    fn trigger(timing: TriggerTiming, events: Vec<TriggerEvent>, row: bool) -> CreateTrigger {
        CreateTrigger {
            or_replace: false,
            name: Ident::new("tr"),
            timing,
            events,
            columns: Vec::new(),
            table: ObjectName::from(vec![Ident::new("t")]),
            constraint: None,
            transitions: Vec::new(),
            row,
            when: None,
            function: ObjectName::from(vec![Ident::new("f")]),
            args: Vec::new(),
        }
    }

    fn col(rt_index: u32, attnum: i16) -> ColumnRef {
        ColumnRef { levels_up: 0, rt_index, attnum, pos: 0 }
    }

    #[test]
    fn check_when_variable_matches_pg18_system_column_rules() {
        let rel = dummy_rel();
        let ctid = system_attnum("ctid").unwrap();
        let tableoid = system_attnum("tableoid").unwrap();

        let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Insert], true), &col(NEW_ROW, ctid)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "BEFORE trigger's WHEN condition cannot reference NEW system columns");

        let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Insert], true), &col(NEW_ROW, tableoid)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "BEFORE trigger's WHEN condition cannot reference NEW system columns");

        let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Insert], true), &col(OLD_ROW, ctid)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_OBJECT_DEFINITION);
        assert_eq!(err.message, "INSERT trigger's WHEN condition cannot reference OLD values");

        let err = check_when_variable(&rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Delete], true), &col(NEW_ROW, ctid)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_OBJECT_DEFINITION);
        assert_eq!(err.message, "DELETE trigger's WHEN condition cannot reference NEW values");

        // PG 18.7 trigger.c:626 allows system columns on OLD and non-BEFORE NEW rows.
        assert!(check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Update], true), &col(OLD_ROW, tableoid)).is_ok());
        assert!(check_when_variable(&rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Insert], true), &col(NEW_ROW, tableoid)).is_ok());

        let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Update], true), &col(OLD_ROW, ctid)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("system column \"ctid\""));

        let err = check_when_variable(&rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Insert], true), &col(NEW_ROW, ctid)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("system column \"ctid\""));
    }
}
