//! CREATE statements other than tables (lease EXE-35): schema, index, sequence, view, enum, domain,
//! composite type, function, role, database; COMMENT; GRANT/REVOKE. Each function is ONE `run_ddl`
//! with the catalog method named below, then `ddl_followup::run_followups` for the outcome's
//! follow-ups, and returns `ExecResult::Command{tag}` with the statement tag (`BoundStatement::tag()`).
//! `IF NOT EXISTS` skips return the same tag; the NOTICE was queued by the catalog.
//!
//! | function | catalog call | data work |
//! |---|---|---|
//! | `exec_create_schema(name, owner, if_not_exists)` | `create_schema` | - |
//! | `exec_create_index(spec)` | `create_index(&spec)` (`Ok(None)` = IF NOT EXISTS skip) | `FollowUp::BuildIndex` -> `index_maint::build_index`; duplicate keys: 23505 `could not create unique index "i"` DETAIL `Key (a)=(1) is duplicated.`; `concurrently` delegates to `concurrent_index::create` under `ShareUpdateExclusive` |
//! | `exec_create_sequence(spec)` | `create_sequence(&spec)` | `CreateSequenceState` -> `seq_create` |
//! | `exec_create_view(v)` | `create_view(&v.spec)`; materialized + `populated` -> `FollowUp::PopulateMatView` | `ctas::populate_matview` |
//! | `exec_create_enum/domain/composite` | `create_enum`, `create_domain`, `create_composite` | - |
//! | `exec_create_function(f)` | `create_function(&f.function, f.or_replace)` | stored, never executed in v1 |
//! | `exec_create_role(spec)` | `create_role(&spec)` | - |
//! | `exec_create_database(d)` | `pg_database` row and the new data tree | 42501, 42P04, 3D000 |
//! | `exec_comment(addr, text)` | `comment_on(&addr, text.as_deref())` (tag `COMMENT`) | - |
//! | `exec_grant(specs, revoke)` | `grant_object_privileges(spec, revoke)` per spec, ONE run_ddl (tag `GRANT`/`REVOKE`) | - |
//! | `exec_grant_role(specs)` / `exec_revoke_role(specs, option, cascade)` | `grant_role` / `revoke_role` per spec (tags `GRANT ROLE` / `REVOKE ROLE`) | - |
//! | `exec_refresh_matview(view, with_data, concurrently)` | `refresh_matview(view, with_data)` (+ `check_refresh_concurrently` when `concurrently`) | `PopulateMatView` when `with_data`: delete all rows + indexes data, repopulate, rebuild indexes |
//! All privilege checks happen inside the catalog calls (42501 `permission denied ...`).
//!
//! Tags follow `BoundStatement::tag()` in `pgarbor-sql` (`ir/stmt.rs`): `CREATE VIEW` vs
//! `CREATE MATERIALIZED VIEW` by `ViewSpec::materialized`, `CREATE FUNCTION` vs `CREATE PROCEDURE`
//! by `FuncKind::Procedure`, `CREATE TYPE` for enums and composites.
//!
//! PG references: `commands/schemacmds.c`, `commands/indexcmds.c`, `commands/sequence.c`,
//! `commands/view.c`, `commands/matview.c` (`ExecRefreshMatView`), `commands/typecmds.c`,
//! `commands/functioncmds.c`, `commands/user.c`, `commands/comment.c`, `catalog/aclchk.c`.
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::ddl::spec::{
    SelfGrant,
    CreateCompositeSpec, CreateDomainSpec, CreateEnumSpec, CreateRoleSpec, CreateSequenceSpec, DefaultPrivilegesSpec, GrantSpec, GrantTarget, IndexSpec,
    MembershipOption, MembershipSpec,
};
use pgarbor_catalog::acl::{parameter_acl_name, RoleGraph};
use pgarbor_catalog::model::{FuncKind, Persistence};
use pgarbor_catalog::{CatalogTxn, ObjectAddress};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_catalog::search_path::{SearchPath, SearchPathItem};
use pgarbor_catalog::persist;
use pgarbor_common::shared_keys::is_shared_key;
use pgarbor_common::{KvRead, MemKv};
use pgarbor_core::txn::WriteBatch;
use pgarbor_core::txn::DatabaseSource;
use std::ops::Bound;
use pgarbor_sql::ir::{ConfigChange, TriggerCommand, BoundCreateDatabase, BoundCreateFunction, BoundCreateView, BoundParameterGrant};
use pgarbor_sql::RawStatement;

use crate::ddl_driver::{lock_new_name, parallel_create_composite, parallel_create_enum, parallel_create_index, with_parallel_create_type, with_parallel_ddl};
use crate::context::{ExecContext, ParameterRights};
use crate::ddl_driver::{run_ddl, LatestCatalog};
use crate::runtime::{Executor, Runtime};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_sql::ir::{BoolExpr, BoolOp, BoundExpr, CaseExpr, ExprKind};
use pgarbor_types::Datum;
use crate::error::is_catalog_retry;
use crate::ddl_followup::run_followups;
use crate::result::ExecResult;
use crate::spi;

/// Run one catalog statement, execute its data follow-ups, and report the command tag.
pub(crate) fn ddl_command<T>(cx: &mut ExecContext, tag: &str, f: impl FnOnce(&mut CatalogTxn) -> Result<T>) -> Result<ExecResult> {
    let (_, outcome) = run_ddl(cx, f)?;
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    Ok(ExecResult::command(tag))
}

/// Statement tag of CREATE [MATERIALIZED] VIEW (`BoundStatement::tag`).
fn view_tag(materialized: bool) -> &'static str {
    if materialized {
        "CREATE MATERIALIZED VIEW"
    } else {
        "CREATE VIEW"
    }
}

/// Statement tag of CREATE FUNCTION / CREATE PROCEDURE (`BoundStatement::tag`).
fn function_tag(kind: &FuncKind) -> &'static str {
    match kind {
        FuncKind::Procedure => "CREATE PROCEDURE",
        _ => "CREATE FUNCTION",
    }
}

/// Unsupported trigger capabilities belong to EXE-35 across all statement paths.
pub(crate) fn unsupported_trigger(feature: &'static str) -> pgarbor_common::PgError {
    pgarbor_common::PgError::unimplemented("EXE-35", feature)
}

/// `CREATE SCHEMA` lost the catalog lock to a transaction that committed after this statement's
/// snapshot (`retry` is that catalog_retry error, raised before any write). PG checked the name
/// against its snapshot before waiting, so when the name is now committed the clash is the
/// `pg_namespace` unique index (23505). Otherwise the session re-runs the statement as usual.
fn schema_lost_wait(cx: &ExecContext, name: &str, owner: Oid, retry: PgError) -> PgError {
    let env = &cx.se.env;
    if env.snapshot().namespace_by_name(name).is_some() {
        return retry;
    }
    // PG fails these before it can collide on the name.
    let checks = pgarbor_catalog::ddl::schema::check_new_schema(
        env.snapshot(),
        env.database(),
        env.current_user(),
        owner,
        name,
    );
    if let Err(e) = checks {
        return e;
    }
    let latest = LatestCatalog { txn: &*cx.txn };
    match pgarbor_catalog::persist::load_data(&latest) {
        Ok(data) if data.namespaces.values().any(|ns| ns.name == name) => {
            pgarbor_catalog::errors::schema_name_committed_while_waiting(name)
        }
        Ok(_) => retry,
        Err(e) => e,
    }
}

/// An object a new or altered object will depend on. It was looked up before the statement waited for the
/// catalog lock.
pub(crate) enum Reference {
    Schema(Oid),
    Type(Oid),
    Function(Oid),
    /// A foreign-data wrapper, or another object of the extensibility kinds.
    Wrapper(Oid),
}

/// PG `dependencyLockAndCheckObject`: a referenced object that another transaction dropped while the statement
/// waited is reported as such, and not looked up anew. Any other error passes through.
pub(crate) fn reference_lost_wait(cx: &ExecContext, refs: &[Reference], err: PgError) -> PgError {
    if !is_catalog_retry(&err) {
        return err;
    }
    let latest = match pgarbor_catalog::persist::load_data(&LatestCatalog { txn: &*cx.txn }) {
        Ok(data) => data,
        Err(e) => return e,
    };
    let seen = cx.se.env.snapshot().data();
    // Only an object the statement saw can have been dropped: builtins are in neither.
    let gone = refs.iter().find_map(|r| match r {
        Reference::Schema(o) => (seen.namespaces.contains_key(o) && !latest.namespaces.contains_key(o)).then_some("schema"),
        Reference::Type(o) => (seen.types.contains_key(o) && !latest.types.contains_key(o)).then_some("type"),
        Reference::Function(o) => (seen.functions.contains_key(o) && !latest.functions.contains_key(o)).then_some("function"),
        Reference::Wrapper(o) => (seen.ext.contains_key(o) && !latest.ext.contains_key(o)).then_some("foreign-data wrapper"),
    });
    match gone {
        Some(what) => PgError::new(SqlState::UNDEFINED_OBJECT, format!("referenced {what} was concurrently dropped")),
        None => err,
    }
}

/// The catalog rows of a new object, which tell the unique name index its `CREATE` can collide on.
#[derive(Clone, Copy)]
pub(crate) enum NameIndex {
    /// A type alone (enum, domain).
    Type,
    /// A sequence or an index: a relation without a row type.
    Class,
    /// A table, view or composite type: the row type is inserted first, then the relation.
    Relation,
}

/// [`schema_lost_wait`] for an object named within a schema: a relation or type of this name that
/// another transaction committed while this statement waited for the catalog lock is a 23505 on the
/// catalog's name index, `IF NOT EXISTS` and `OR REPLACE` included. Any other error passes through.
pub(crate) fn name_lost_wait(cx: &ExecContext, index: NameIndex, namespace: Oid, name: &str, err: PgError) -> PgError {
    if !is_catalog_retry(&err) {
        return err;
    }
    let err = reference_lost_wait(cx, &[Reference::Schema(namespace)], err);
    if !is_catalog_retry(&err) {
        return err;
    }
    let data = match pgarbor_catalog::persist::load_data(&LatestCatalog { txn: &*cx.txn }) {
        Ok(data) => data,
        Err(e) => return e,
    };
    let env = &cx.se.env;
    // A relation with a row type; sequences and indexes have none.
    let new_relation = data
        .relations
        .iter()
        .any(|(oid, r)| r.namespace == namespace && r.name == name && env.snapshot().relation(*oid).is_none());
    let new_untyped = data
        .indexes
        .iter()
        .any(|(oid, i)| i.namespace == namespace && i.name == name && env.snapshot().index(*oid).is_none())
        || data
            .sequences
            .iter()
            .any(|(oid, s)| s.namespace == namespace && s.name == name && env.snapshot().sequence(*oid).is_none());
    let new_type = new_relation
        || data.types.iter().any(|(oid, t)| {
            t.namespace == namespace && t.name == name && pgarbor_types::TypeEnv::type_info(env, *oid).is_none()
        });
    let (catalog, prefix) = match index {
        NameIndex::Type | NameIndex::Relation if new_type => ("pg_type", "typ"),
        NameIndex::Class | NameIndex::Relation if new_relation || new_untyped => ("pg_class", "rel"),
        _ => return err,
    };
    pgarbor_catalog::errors::object_name_committed_while_waiting(catalog, prefix, name, namespace)
}

pub fn exec_create_schema(
    cx: &mut ExecContext,
    name: &str,
    owner: Oid,
    if_not_exists: bool,
    elements: &[RawStatement],
) -> Result<ExecResult> {
    let created = match ddl_command(cx, "CREATE SCHEMA", |ddl| ddl.create_schema(name, owner, if_not_exists)) {
        Ok(done) => done,
        Err(e) if is_catalog_retry(&e) => return Err(schema_lost_wait(cx, name, owner, e)),
        Err(e) => return Err(e),
    };
    if !elements.is_empty() {
        let saved = cx.se.env.clone();
        let done = run_schema_elements(cx, name, owner, elements);
        cx.se.env = saved.with_snapshot(cx.se.env.snapshot().clone());
        cx.stmt.tables.borrow_mut().clear();
        done?;
    }
    Ok(created)
}

/// Run the elements of `CREATE SCHEMA name` as the schema's owner, with the new schema in front of the
/// session's search_path, so each one sees the objects of those before it.
fn run_schema_elements(cx: &mut ExecContext, name: &str, owner: Oid, elements: &[RawStatement]) -> Result<()> {
    let mut path = match cx.se.guc.get("search_path") {
        Some(value) => SearchPath::parse(&value)?,
        None => SearchPath::default(),
    };
    path.items.insert(0, SearchPathItem::Name(name.to_string()));
    cx.se.env = cx.se.env.with_current_user(owner, &path)?;
    cx.stmt.tables.borrow_mut().clear();
    for element in pgarbor_sql::schema_elements::arrange(elements, name)? {
        let bound = spi::bind(cx, &element, &[], None)?;
        cx.se.notices.borrow_mut().extend(bound.notices.iter().cloned());
        let plan = spi::plan(cx, &bound.statement, &bound.param_types)?;
        crate::event_trigger::as_part(|| {
            spi::execute_bound(cx, &bound.statement, plan.as_ref(), &bound.param_types, &[])
        })?;
    }
    Ok(())
}

/// CREATE INDEX reads the table once, so no writer may be active while it does and every committed
/// row must be visible to it: PG `DefineIndex` takes the same `ShareLock`. CONCURRENTLY lets them
/// write (`concurrent_index`), except to a temporary table, which has no other writers.
pub fn exec_create_index(cx: &mut ExecContext, spec: &IndexSpec) -> Result<ExecResult> {
    use pgarbor_core::{locks::LockMode, WaitPolicy};
    let temporary = cx.se.env.snapshot().relation(spec.table).is_some_and(|r| r.persistence == Persistence::Temp);
    let concurrently = spec.concurrently && !temporary;
    let mode = if concurrently { LockMode::ShareUpdateExclusive } else { LockMode::Share };
    if !cx.txn.lock_relation(spec.table, mode, WaitPolicy::Block)? {
        return Err(crate::error::relation_lock_not_available(&spec.table.to_string()));
    }
    // The index of a partitioned table is built on every partition too, unless it is written `ONLY` (PG
    // `DefineIndex`), and writers can name a partition.
    if !spec.only && cx.se.env.snapshot().is_partitioned(spec.table) {
        crate::rel_locks::lock_descendants(cx, spec.table, mode)?;
    }
    let read: &[pgarbor_common::Oid] = if concurrently { &[] } else { std::slice::from_ref(&spec.table) };
    let parallel = !concurrently && parallel_create_index(cx, spec.table);
    with_parallel_ddl(cx, parallel, |cx| {
        crate::ddl_followup::with_table_rows(cx, read, |cx| create_index(cx, spec, concurrently))
    })
}

fn create_index(cx: &mut ExecContext, spec: &IndexSpec, concurrently: bool) -> Result<ExecResult> {
    crate::temp::check_not_other_temp(&cx.se.env, spec.table, "create indexes")?;
    crate::after::check_not_in_use(cx, cx.se.env.snapshot(), spec.table, "CREATE INDEX")?;
    evaluate_constant_calls(cx, spec)?;
    if concurrently {
        return crate::concurrent_index::create(cx, spec);
    }
    if let Some(name) = &spec.name
        && let Some(namespace) = cx.se.env.snapshot().relation(spec.table).map(|r| r.namespace) {
            lock_new_name(cx, namespace, name).map_err(|e| name_lost_wait(cx, NameIndex::Class, namespace, name, e))?;
        }
    ddl_command(cx, "CREATE INDEX", |ddl| ddl.create_index(spec))
}

/// PG simplifies the expressions and the predicate of an index while the index is created
/// (`RelationGetIndexPredicate`), which evaluates what is constant in them, calls of IMMUTABLE functions
/// included, whether or not the table has rows. As in `build_index`, the functions run as the table's owner,
/// under `pg_catalog, pg_temp`, in a security-restricted operation.
fn evaluate_constant_calls(cx: &mut ExecContext, spec: &IndexSpec) -> Result<()> {
    let mut bound = Vec::new();
    for stored in spec.keys.iter().filter_map(|k| k.expr.as_ref()).chain(spec.predicate.as_ref()) {
        bound.push(crate::ddl_table::bind_altered(cx, spec.table, stored)?.0);
    }
    // A mutable function is what the statement fails on (`CheckMutability`), before anything is evaluated.
    if bound.is_empty() || bound.iter().any(|e| e.volatility() != Volatility::Immutable) {
        return Ok(());
    }
    let env = &cx.se.env;
    let owner = env.snapshot().relation(spec.table).map_or_else(|| env.current_user(), |r| r.owner);
    crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        bound.iter().try_for_each(|e| fold_part(&mut ex, e, false))
    })
}

/// What PG `eval_const_expressions` folds, walked in the order PG simplifies it, so that only the parts PG
/// folds are evaluated. `case_bound`: the innermost simple `CASE` has a constant operand, which is the value
/// of its `CaseTestValue` (on `rt.case_stack`).
fn fold_part(ex: &mut Executor, e: &BoundExpr, case_bound: bool) -> Result<()> {
    if !varies(e, case_bound) {
        return crate::eval::eval(ex, e, &[]).map(drop);
    }
    match &e.kind {
        ExprKind::Case(case) => fold_case(ex, case, case_bound),
        ExprKind::Bool(b) if b.op != BoolOp::Not => fold_connective(ex, b, case_bound).map(drop),
        ExprKind::Coalesce(args) => {
            // PG drops the NULL constants and ends the list at the first non-NULL constant.
            for arg in args {
                if varies(arg, case_bound) {
                    fold_part(ex, arg, case_bound)?;
                } else if !matches!(crate::eval::eval(ex, arg, &[])?, Datum::Null) {
                    break;
                }
            }
            Ok(())
        }
        _ => {
            let mut result = Ok(());
            e.for_each_child(&mut |child| {
                if result.is_ok() {
                    result = fold_part(ex, child, case_bound);
                }
            });
            result
        }
    }
}

/// Whether `e` depends on a row, or is not folded by PG at all, given whether `CaseTestValue` is a constant.
/// A domain coercion is never folded (`CoerceToDomain`: its checks run at execution).
pub(crate) fn varies(e: &BoundExpr, case_bound: bool) -> bool {
    e.volatility() != Volatility::Immutable
        || e.any(&mut |n| match &n.kind {
            ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Param(_) | ExprKind::SubLink(_) | ExprKind::CoerceToDomain(_) => true,
            ExprKind::CaseTestValue => !case_bound,
            _ => false,
        })
}

/// PG `simplify_or_arguments` / `simplify_and_arguments`: a nested connective of the same kind is flattened,
/// and the first constant that decides the result (TRUE in OR, FALSE in AND) ends the list. `Ok(true)`: decided.
fn fold_connective(ex: &mut Executor, b: &BoolExpr, case_bound: bool) -> Result<bool> {
    let decides = b.op == BoolOp::Or;
    for arg in &b.args {
        match &arg.kind {
            ExprKind::Bool(inner) if inner.op == b.op => {
                if fold_connective(ex, inner, case_bound)? {
                    return Ok(true);
                }
            }
            _ if varies(arg, case_bound) => fold_part(ex, arg, case_bound)?,
            _ => {
                if matches!(crate::eval::eval(ex, arg, &[])?, Datum::Bool(v) if v == decides) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// PG `eval_const_expressions_mutator` for CASE. A constant operand becomes the `CaseTestValue` of every arm.
fn fold_case(ex: &mut Executor, case: &CaseExpr, case_bound: bool) -> Result<()> {
    let mut operand = None;
    if let Some(arg) = &case.arg {
        if varies(arg, case_bound) {
            fold_part(ex, arg, case_bound)?;
        } else {
            operand = Some(crate::eval::eval(ex, arg, &[])?);
        }
    }
    let bound = operand.is_some();
    if let Some(value) = operand {
        ex.rt.case_stack.push(value);
    }
    let outcome = fold_arms(ex, case, bound);
    if bound {
        ex.rt.case_stack.pop();
    }
    outcome
}

fn fold_arms(ex: &mut Executor, case: &CaseExpr, bound: bool) -> Result<()> {
    for arm in &case.arms {
        if !varies(&arm.cond, bound) {
            // A constant condition: FALSE and NULL drop the arm unfolded; TRUE makes its result the CASE's
            // default, and the arms and the default after it are never reached.
            if matches!(crate::eval::eval(ex, &arm.cond, &[])?, Datum::Bool(true)) {
                return fold_part(ex, &arm.result, bound);
            }
            continue;
        }
        fold_part(ex, &arm.cond, bound)?;
        fold_part(ex, &arm.result, bound)?;
    }
    match &case.default {
        Some(default) => fold_part(ex, default, bound),
        None => Ok(()),
    }
}

pub fn exec_create_sequence(cx: &mut ExecContext, spec: &CreateSequenceSpec) -> Result<ExecResult> {
    ddl_command(cx, "CREATE SEQUENCE", |ddl| ddl.create_sequence(spec))
        .map_err(|e| name_lost_wait(cx, NameIndex::Class, spec.namespace, &spec.name, e))
}

pub fn exec_create_view(cx: &mut ExecContext, v: &BoundCreateView) -> Result<ExecResult> {
    // A materialized view that names no access method takes `default_table_access_method`.
    let mut spec = std::borrow::Cow::Borrowed(&v.spec);
    if spec.materialized && spec.access_method.is_none()
        && let Some(name) = cx.se.guc.get("default_table_access_method").filter(|n| n != "heap") {
            spec.to_mut().access_method = Some(name);
        }
    // Analysis locks what the query names; filling a materialized view reads through views as well.
    crate::rel_locks::lock_queried(cx, &spec.query.depends_on, spec.materialized)?;
    // PG `DefineVirtualRelation` locks the view it replaces.
    if spec.or_replace && !spec.materialized {
        let env = cx.se.env.clone();
        if let Some(ClassRef::Relation(existing)) = env.snapshot().class_in_namespace(spec.namespace, &spec.name) {
            crate::rel_locks::lock_relation(cx, existing, pgarbor_core::locks::LockMode::AccessExclusive)?;
        }
    }
    if spec.materialized {
        let dep_oids = spec
            .query
            .depends_on
            .iter()
            .filter(|a| a.class == pgarbor_catalog::model::ObjClass::Relation)
            .map(|a| a.oid);
        crate::ctas::check_matview_masking_oids(cx, cx.masking(), dep_oids)?;
    }
    let (_, outcome) = run_ddl(cx, |ddl| ddl.create_view(&spec))
        .map_err(|e| name_lost_wait(cx, NameIndex::Relation, spec.namespace, &spec.name, e))?;
    let mut populated = None;
    for follow_up in &outcome.follow_ups {
        match follow_up {
            pgarbor_catalog::FollowUp::PopulateMatView { relation } => {
                populated = Some(crate::ctas::populate_matview(cx, *relation)?);
            }
            other => run_followups(cx, std::slice::from_ref(other), None, &[])?,
        }
    }
    Ok(ExecResult::command(match populated {
        Some(n) => format!("SELECT {n}"),
        None => view_tag(v.spec.materialized).to_string(),
    }))
}

pub fn exec_create_enum(cx: &mut ExecContext, spec: &CreateEnumSpec) -> Result<ExecResult> {
    with_parallel_create_type(cx, parallel_create_enum(cx, spec), spec.namespace, &spec.name, |cx| ddl_command(cx, "CREATE TYPE", |ddl| ddl.create_enum(spec)))
        .map_err(|e| name_lost_wait(cx, NameIndex::Type, spec.namespace, &spec.name, e))
}

pub fn exec_create_domain(cx: &mut ExecContext, spec: &CreateDomainSpec) -> Result<ExecResult> {
    ddl_command(cx, "CREATE DOMAIN", |ddl| ddl.create_domain(spec))
        .map_err(|e| name_lost_wait(cx, NameIndex::Type, spec.namespace, &spec.name, e))
        .map_err(|e| reference_lost_wait(cx, &[Reference::Type(spec.base.oid)], e))
}

pub fn exec_create_composite(cx: &mut ExecContext, spec: &CreateCompositeSpec) -> Result<ExecResult> {
    with_parallel_create_type(cx, parallel_create_composite(cx, spec), spec.namespace, &spec.name, |cx| ddl_command(cx, "CREATE TYPE", |ddl| ddl.create_composite(spec)))
        .map_err(|e| name_lost_wait(cx, NameIndex::Relation, spec.namespace, &spec.name, e))
}

pub fn exec_create_function(cx: &mut ExecContext, f: &BoundCreateFunction) -> Result<ExecResult> {
    let mut function = f.function.clone();
    function.config = routine_config(cx, Vec::new(), &f.config)?;
    // PG applies the settings while it validates the body, so a missing object is an error then.
    if cx.se.env.check_function_bodies() {
        for (name, value) in function.config.iter().filter_map(|c| c.split_once('=')) {
            cx.se.env.snapshot().check_setting_object(name, value)?;
            if name == "temp_tablespaces" {
                cx.se.env.check_temp_tablespace_list(value)?;
            }
        }
    }
    if let Some(body) = &function.sql_body {
        crate::rel_locks::lock_queried(cx, &body.depends_on, false)?;
    }
    let mut made = 0;
    let result = ddl_command(cx, function_tag(&function.kind), |ddl| {
        if let Some(shell) = &f.new_shell_return {
            function.ret = ddl.create_return_shell(shell)?;
        }
        made = ddl.create_function(&function, f.or_replace)?;
        Ok(made)
    })
    .map_err(|e| reference_lost_wait(cx, &function_references(&f.function), e))?;
    if f.or_replace {
        cx.se.services.forget_plpgsql_analyses(made);
    }
    // PG `fmgr_c_validator`: the file and the symbol must be there, whatever check_function_bodies says.
    if let Some(file) = &function.probin {
        match pgarbor_catalog::native::bundled(file) {
            Some(symbols) if !symbols.contains(&function.body.as_str()) => {
                let message = format!("could not find function \"{}\" in file \"{file}\"", function.body);
                return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, message));
            }
            Some(_) => {}
            None => {
                crate::native::function(file, &function.body)?;
            }
        }
    }
    if let Some(validator) = f.validator {
        crate::plfunc::validate_function(cx, validator, made)?;
    } else if function.language == pgarbor_catalog::builtin::LANG_PLPGSQL && cx.se.env.check_function_bodies() {
        crate::plfunc::note_compiled_name(cx, made)?;
    }
    Ok(result)
}

/// The schema, the types and the objects of a SQL-standard body that a function depends on.
fn function_references(function: &pgarbor_catalog::model::Function) -> Vec<Reference> {
    let mut refs = vec![Reference::Schema(function.namespace), Reference::Type(function.ret)];
    refs.extend(function.args.iter().map(|a| Reference::Type(a.type_oid)));
    let body = function.sql_body.iter().flat_map(|body| &body.depends_on);
    refs.extend(function.depends_on.iter().chain(body).filter_map(|on| match on.class {
        pgarbor_catalog::model::ObjClass::Type => Some(Reference::Type(on.oid)),
        pgarbor_catalog::model::ObjClass::Proc => Some(Reference::Function(on.oid)),
        pgarbor_catalog::model::ObjClass::Namespace => Some(Reference::Schema(on.oid)),
        _ => None,
    }));
    refs
}

/// PG `check_default_text_search_config` at CREATE FUNCTION (`PGC_S_TEST`): a configuration that does not exist
/// is a NOTICE and the value is stored as written. With `check_function_bodies` on, the SET is validated for real
/// and the statement fails. `Ok(None)`: not this case, the ordinary setting check applies.
fn unknown_text_search_config(cx: &ExecContext, name: &str, values: &[String]) -> Result<Option<String>> {
    let ([value], true) = (values, name.eq_ignore_ascii_case("default_text_search_config")) else { return Ok(None) };
    if cx.se.env.ts_config_setting(value).is_ok() {
        return Ok(None);
    }
    cx.notice(
        PgError::new(SqlState::UNDEFINED_OBJECT, format!("text search configuration \"{value}\" does not exist"))
            .with_severity(Severity::Notice),
    );
    if cx.se.env.check_function_bodies() {
        cx.se.env.ts_config_setting(value)?;
    }
    Ok(Some(format!("default_text_search_config={value}")))
}

/// PG `check_role` and `check_session_authorization` for a setting that is only stored: the role may be made or
/// granted later, so a missing or forbidden one is a notice.
fn notice_unusable_role(cx: &ExecContext, entry: &str) -> Result<()> {
    let Some((name, value)) = entry.split_once('=') else { return Ok(()) };
    if let Some(missing) = cx.se.env.snapshot().missing_setting_object(name, value)? {
        cx.notice(PgError::new(SqlState::UNDEFINED_OBJECT, missing).with_severity(Severity::Notice));
        return Ok(());
    }
    if name == "temp_tablespaces" {
        let snap = cx.se.env.snapshot();
        let names = pgarbor_catalog::search_path::split_identifier_string(value).unwrap_or_default();
        for name in names.iter().filter(|n| !n.is_empty() && snap.tablespace_by_name(n).is_none()) {
            let e = format!("tablespace \"{name}\" does not exist");
            cx.notice(PgError::new(SqlState::UNDEFINED_OBJECT, e).with_severity(Severity::Notice));
        }
        return Ok(());
    }
    let session = name == "session_authorization";
    if !session && (name != "role" || value == "none") {
        return Ok(());
    }
    let snapshot = cx.se.env.snapshot();
    let (code, message) = match snapshot.role_by_name(value) {
        None => (SqlState::UNDEFINED_OBJECT, format!("role \"{value}\" does not exist")),
        Some(target) => {
            let graph = RoleGraph::build(snapshot, cx.se.env.database())?;
            let (allowed, action) = if session {
                let connected = cx.se.guc.connection_value("session_authorization");
                let user = connected.and_then(|n| snapshot.role_by_name(&n)).map_or(0, |r| r.oid);
                (target.oid == user || graph.is_superuser(user), "set session authorization")
            } else {
                (graph.can_set_role(cx.se.env.session_user(), target.oid)?, "set role")
            };
            if allowed {
                return Ok(());
            }
            (SqlState::INSUFFICIENT_PRIVILEGE, format!("permission will be denied to {action} \"{value}\""))
        }
    };
    cx.notice(PgError::new(code, message).with_severity(Severity::Notice));
    Ok(())
}

/// The `proconfig` list after applying the `SET` / `RESET` clauses, in order, to `config` (PG
/// `update_proconfig_value`).
pub(crate) fn routine_config(cx: &ExecContext, mut config: Vec<String>, changes: &[ConfigChange]) -> Result<Vec<String>> {
    fn named(entry: &str, name: &str) -> bool {
        entry.split_once('=').is_some_and(|(n, _)| n.eq_ignore_ascii_case(name))
    }
    fn put(config: &mut Vec<String>, entry: String) {
        let name = entry.split_once('=').map_or(entry.as_str(), |(n, _)| n).to_string();
        match config.iter_mut().find(|c| named(c, &name)) {
            Some(slot) => *slot = entry,
            None => config.push(entry),
        }
    }
    cx.se.guc.set_parameter_rights(ParameterRights::of(&cx.se.env)?);
    for change in changes {
        match change {
            ConfigChange::Set { name, values } => {
                let entry = match unknown_text_search_config(cx, name, values)? {
                    Some(entry) => entry,
                    None => cx.se.guc.routine_setting(name, values)?,
                };
                notice_unusable_role(cx, &entry)?;
                put(&mut config, entry);
            }
            ConfigChange::FromCurrent { name } => {
                // The current value is already in stored form, so it must not be quoted again.
                let Some(value) = cx.se.guc.get(name) else {
                    return Err(PgError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("unrecognized configuration parameter \"{name}\""),
                    ));
                };
                let checked = cx.se.guc.routine_setting(name, std::slice::from_ref(&value))?;
                let canonical = checked.split_once('=').map_or(name.as_str(), |(n, _)| n);
                let entry = format!("{canonical}={value}");
                notice_unusable_role(cx, &entry)?;
                put(&mut config, entry);
            }
            ConfigChange::Reset { name } => config.retain(|c| !named(c, name)),
            ConfigChange::ResetAll => config.clear(),
        }
    }
    Ok(config)
}

pub fn exec_create_role(cx: &mut ExecContext, spec: &CreateRoleSpec) -> Result<ExecResult> {
    let mut spec = spec.clone();
    let role_name = spec.name.clone();
    if let Some(p) = &mut spec.password {
        *p = crate::role_password::encrypt_password_for(cx, p, &role_name)?;
    }
    let self_grant = cx.se.guc.get("createrole_self_grant").unwrap_or_default();
    let self_grant = pgarbor_catalog::search_path::split_identifier_string(&self_grant).unwrap_or_default();
    let listed = |word: &str| self_grant.iter().any(|w| w.eq_ignore_ascii_case(word));
    if listed("set") || listed("inherit") {
        spec.self_grant = Some(SelfGrant { inherit: listed("inherit"), set: listed("set") });
    }
    ddl_command(cx, "CREATE ROLE", |ddl| ddl.create_role(&spec))
}

pub fn exec_create_database(cx: &mut ExecContext, d: &BoundCreateDatabase) -> Result<ExecResult> {
    cx.txn.check_writable("CREATE DATABASE")?;
    let new = pgarbor_catalog::ddl::schema::NewDatabase {
        name: &d.name,
        owner: d.owner.as_deref(),
        template: d.template.as_deref(),
        encoding: d.encoding,
        lc_collate: d.lc_collate.as_deref(),
        lc_ctype: d.lc_ctype.as_deref(),
        locale: d.locale.as_deref(),
        is_builtin_locale: d.is_builtin_locale,
        is_icu_locale: d.is_icu_locale,
        icu_rules: d.icu_rules.as_deref(),
        locale_provider: d.locale_provider,
        collation_version: d.collation_version.as_deref(),
        connection_limit: d.connection_limit,
        is_template: d.is_template,
        allow_connections: d.allow_connections,
        tablespace: d.tablespace.as_deref(),
        strategy: d.strategy.as_deref(),
        oid: d.oid,
    };
    // Only a database that leaves the tablespace of its template can clash with relations of the template.
    let template = cx.se.env.snapshot().database_by_name(d.template.as_deref().unwrap_or("template1")).map(|t| t.oid);
    let template = match template.filter(|_| d.tablespace.is_some()) {
        Some(oid) => crate::tablespace::committed_catalog(cx, oid)?,
        None => None,
    };
    let mut made = None;
    let result = ddl_command(cx, "CREATE DATABASE", |ddl| {
        made = Some(ddl.create_database(&new, template.as_ref())?);
        Ok(())
    })?;
    let (oid, template) = made.ok_or_else(|| PgError::internal("CREATE DATABASE made no row"))?;
    let source = match template {
        Some(t) => DatabaseSource::Copy(t),
        None => DatabaseSource::Fresh(pristine_database(oid)?),
    };
    let from_template1 = d.template.as_deref().unwrap_or("template1") == "template1"
        && matches!(source, DatabaseSource::Fresh(_))
        && cx.txn.committed_database(TEMPLATE1_DATABASE)?.is_some();
    let source = if from_template1 { DatabaseSource::Copy(TEMPLATE1_DATABASE) } else { source };
    cx.txn.create_database(oid, source)?;
    Ok(result)
}

/// `template1`, the one built-in database that takes connections. It has no tree until the first one
/// (`pgarbor` makes it then), and from then on new databases are copies of it.
pub const TEMPLATE1_DATABASE: Oid = 1;

/// The local entries of a freshly bootstrapped database (shared catalog rows live elsewhere).
pub fn pristine_database(oid: Oid) -> Result<WriteBatch> {
    let mut kv = MemKv::default();
    persist::bootstrap(&mut kv)?;
    // A stamp no DDL uses, so cached snapshots of other databases are never taken for this one.
    persist::bump_version(&mut kv, (1 << 63) | u64::from(oid))?;
    let mut entries = std::collections::BTreeMap::new();
    for item in kv.scan(Bound::Unbounded, Bound::Unbounded)? {
        let (key, value) = item?;
        if !is_shared_key(&key) {
            entries.insert(key.to_vec(), Some(value.to_vec()));
        }
    }
    Ok(WriteBatch::from_map(entries))
}

pub fn exec_comment(cx: &mut ExecContext, addr: &ObjectAddress, text: Option<&str>) -> Result<ExecResult> {
    if let Some(relation) = crate::rel_locks::owning_relation(cx.se.env.snapshot(), addr) {
        crate::rel_locks::lock_relation(cx, relation, pgarbor_core::locks::LockMode::ShareUpdateExclusive)?;
    }
    let shared_change = if matches!(
        addr.class,
        pgarbor_catalog::model::ObjClass::Role
            | pgarbor_catalog::model::ObjClass::Database
            | pgarbor_catalog::model::ObjClass::Tablespace
    ) {
        let key = pgarbor_catalog::txn::CatalogTxn::description_key_for(addr);
        let existed = key.as_ref().is_some_and(|k| cx.se.env.snapshot().description(k).is_some());
        let clearing = text.is_none_or(str::is_empty);
        match (existed, clearing) {
            (false, false) => Some([1i64, 0, 0]),
            (true, false) => Some([0, 1, 0]),
            (true, true) => Some([0, 0, 1]),
            (false, true) => None,
        }
    } else {
        None
    };
    let out = ddl_command(cx, "COMMENT", |ddl| ddl.comment_on(addr, text))?;
    if let Some([ins, upd, del]) = shared_change {
        let (_, subxact) = cx.txn.writer_id();
        if let Some(stats) = cx.txn.stats() {
            stats.changed(subxact, pgarbor_catalog::builtin::relid::PG_SHDESCRIPTION, ins, upd, del);
        }
    }
    Ok(out)
}

/// PG `ExecGrant_Relation`: when a target relation vanished from `pg_class` while GRANT/REVOKE
/// waited, report `cache lookup failed for relation <oid>` instead of retrying into 42P01.
fn grant_lost_wait(cx: &ExecContext, targets: &[Oid], err: PgError) -> PgError {
    if !is_catalog_retry(&err) || targets.is_empty() {
        return err;
    }
    let latest = match pgarbor_catalog::persist::load_data(&LatestCatalog { txn: &*cx.txn }) {
        Ok(data) => data,
        Err(e) => return e,
    };
    let seen = cx.se.env.snapshot().data();
    for &oid in targets {
        let existed =
            seen.relations.contains_key(&oid) || seen.sequences.contains_key(&oid) || seen.indexes.contains_key(&oid);
        let exists = latest.relations.contains_key(&oid)
            || latest.sequences.contains_key(&oid)
            || latest.indexes.contains_key(&oid);
        if existed && !exists {
            return pgarbor_catalog::errors::cache_lookup_failed("relation", oid);
        }
    }
    err
}

pub fn exec_grant(cx: &mut ExecContext, specs: &[GrantSpec], revoke: bool) -> Result<ExecResult> {
    let tag = if revoke { "REVOKE" } else { "GRANT" };
    let targets: Vec<Oid> = specs
        .iter()
        .filter_map(|spec| match &spec.target {
            pgarbor_catalog::ddl::spec::GrantTarget::Object(address)
                if address.class == pgarbor_catalog::model::ObjClass::Relation =>
            {
                Some(address.oid)
            }
            _ => None,
        })
        .collect();
    for &oid in &targets {
        crate::rel_locks::lock_relation(cx, oid, pgarbor_core::locks::LockMode::AccessShare)
            .map_err(|e| grant_lost_wait(cx, &targets, e))?;
    }
    ddl_command(cx, tag, |ddl| {
        for spec in specs {
            ddl.grant_object_privileges(spec, revoke)?;
        }
        Ok(())
    })
    .map_err(|e| grant_lost_wait(cx, &targets, e))
}

/// `GRANT` / `REVOKE .. ON PARAMETER ..`. Every name of a GRANT is checked before the roles and privileges;
/// a REVOKE ignores parameters without privileges, known or not.
pub fn exec_parameter_grant(cx: &mut ExecContext, grant: &BoundParameterGrant) -> Result<ExecResult> {
    let mut names = Vec::with_capacity(grant.parameters.len());
    for parameter in &grant.parameters {
        let name = parameter_acl_name(parameter);
        if !grant.revoke && cx.se.env.snapshot().parameter_acl(&name).is_none() {
            cx.se.guc.check_parameter_name(parameter)?;
        }
        names.push(name);
    }
    let spec = grant.spec.clone()?;
    ddl_command(cx, if grant.revoke { "REVOKE" } else { "GRANT" }, |ddl| {
        for name in names {
            let target = GrantTarget::Parameter(name);
            ddl.grant_object_privileges(&GrantSpec { target, ..spec.clone() }, grant.revoke)?;
        }
        Ok(())
    })
}

pub fn exec_alter_default_privileges(cx: &mut ExecContext, spec: &DefaultPrivilegesSpec) -> Result<ExecResult> {
    ddl_command(cx, "ALTER DEFAULT PRIVILEGES", |ddl| ddl.alter_default_privileges(spec))
}

pub fn exec_grant_role(cx: &mut ExecContext, specs: &[MembershipSpec]) -> Result<ExecResult> {
    ddl_command(cx, "GRANT ROLE", |ddl| {
        for spec in specs {
            ddl.grant_role(spec)?;
        }
        Ok(())
    })
}

pub fn exec_revoke_role(cx: &mut ExecContext, specs: &[MembershipSpec], option: Option<MembershipOption>, cascade: bool) -> Result<ExecResult> {
    ddl_command(cx, "REVOKE ROLE", |ddl| {
        for spec in specs {
            ddl.revoke_role(spec, option, cascade)?;
        }
        Ok(())
    })
}

/// The locks `REFRESH MATERIALIZED VIEW` holds. PG `RefreshMatViewByOid` takes EXCLUSIVE when
/// CONCURRENTLY (readers continue; the difference is then applied as DML) and ACCESS EXCLUSIVE
/// otherwise, where the heap swap and index rebuild add EXCLUSIVE and SHARE.
fn lock_for_refresh(cx: &mut ExecContext, view: Oid, with_data: bool, concurrently: bool) -> Result<()> {
    use pgarbor_core::locks::LockMode::{AccessExclusive, AccessShare, Exclusive, RowExclusive, Share};
    let indexed = !cx.se.env.snapshot().indexes_of(view).is_empty();
    let modes: &[_] = match (concurrently, with_data && indexed) {
        (true, _) => &[Exclusive, AccessShare, RowExclusive],
        (false, true) => &[AccessExclusive, Exclusive, Share],
        (false, false) => &[AccessExclusive, Exclusive],
    };
    for &mode in modes {
        crate::rel_locks::lock_relation(cx, view, mode)?;
    }
    Ok(())
}

pub fn exec_refresh_matview(cx: &mut ExecContext, view: Oid, with_data: bool, concurrently: bool) -> Result<ExecResult> {
    // MAINTAIN, not ownership, permits a refresh; it is asked for before the lock.
    crate::perm::require_relation_privilege(&cx.se, view, pgarbor_catalog::model::acl_mode::MAINTAIN, &[])?;
    // The new contents are computed with the snapshot taken before any lock wait.
    cx.txn.pin_snapshot();
    lock_for_refresh(cx, view, with_data, concurrently)?;
    // The query's tables too, before the catalog lock that the refresh takes.
    let env = cx.se.env.clone();
    if let Some(query) = env.snapshot().relation(view).and_then(|r| r.view.as_ref()).map(|v| &v.query) {
        crate::rel_locks::lock_queried(cx, &query.depends_on, true)?;
    }
    crate::after::check_not_in_use(cx, cx.se.env.snapshot(), view, "REFRESH MATERIALIZED VIEW")?;
    let folded_usable = if concurrently {
        let owner = env.snapshot().relation(view).map_or_else(|| env.current_user(), |r| r.owner);
        crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
            crate::ctas::has_usable_matview_index(cx, view)
        })
        .unwrap_or(false)
    } else {
        false
    };
    let (_, outcome) = run_ddl(cx, |ddl| {
        if concurrently {
            // PG (`ExecRefreshMatView`): not-populated is checked first, then the option conflict (42601),
            // then the unique-index requirement (inside `check_refresh_concurrently`).
            if !with_data {
                let snap = ddl.snapshot()?;
                let populated = snap.relation(view).and_then(|r| r.view.as_ref()).map(|v| v.populated).unwrap_or(false);
                if populated {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        "CONCURRENTLY and WITH NO DATA options cannot be used together",
                    ));
                }
            }
            ddl.check_refresh_concurrently_with(view, |ix| {
                pgarbor_catalog::ddl::view::is_usable_unique_index(ix)
                    || (folded_usable
                        && ix.unique
                        && ix.immediate
                        && ix.valid
                        && !ix.keys.is_empty()
                        && ix.keys.iter().all(|k| matches!(k.column, Some(a) if a > 0)))
            })?;
        }
        ddl.refresh_matview(view, with_data)
    })?;
    let mut built = Vec::new();
    for follow_up in &outcome.follow_ups {
        match follow_up {
            pgarbor_catalog::FollowUp::PopulateMatView { relation } if concurrently => {
                crate::ctas::populate_matview_concurrently(cx, *relation)?;
            }
            pgarbor_catalog::FollowUp::PopulateMatView { relation } => {
                built = crate::ctas::refresh_matview_data(cx, *relation)?;
            }
            other => run_followups(cx, std::slice::from_ref(other), None, &[])?,
        }
    }
    cx.txn.unpin_snapshot();
    // CONCURRENTLY changes rows in place; the plain form swaps in new storage (PG `refresh_by_heap_swap`,
    // also WITH NO DATA), so the view and its indexes get new files.
    if !concurrently {
        let mut files = vec![view];
        files.extend(cx.se.env.snapshot().indexes_of(view).iter().map(|i| i.oid));
        crate::utility::new_filenodes(cx, files)?;
        crate::analyze::sizes::record_refresh(cx, view, &built)?;
    }
    Ok(ExecResult::command("REFRESH MATERIALIZED VIEW"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use pgarbor_catalog::CatalogEnv;
    use pgarbor_types::context::IoConfig;

    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;

    /// A transaction whose kv holds a bootstrapped catalog, plus the matching env.
    fn setup() -> (MemTxn, CatalogEnv) {
        let (kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
        let mut txn = MemTxn::new();
        txn.kv = kv;
        (txn, env)
    }

    #[test]
    fn view_and_function_tags() {
        assert_eq!(view_tag(false), "CREATE VIEW");
        assert_eq!(view_tag(true), "CREATE MATERIALIZED VIEW");
        assert_eq!(function_tag(&FuncKind::Procedure), "CREATE PROCEDURE");
        assert_eq!(function_tag(&FuncKind::Function), "CREATE FUNCTION");
        assert_eq!(function_tag(&FuncKind::Window), "CREATE FUNCTION");
    }

    #[test]
    fn create_database_is_feature_not_supported() {
        let (mut txn, env) = setup();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let d = BoundCreateDatabase {
            name: "other".to_string(),
            owner: None,
            template: None,
            encoding: None,
            lc_collate: None,
            lc_ctype: None,
            locale: None,
            is_builtin_locale: false,
            is_icu_locale: false,
            icu_rules: None,
            locale_provider: None,
            collation_version: None,
            connection_limit: -1,
            is_template: false,
            allow_connections: true,
            tablespace: None,
            strategy: None,
            oid: None,
        };
        match exec_create_database(&mut cx, &d) {
            Ok(_) => panic!("an in-memory transaction has no database trees"),
            Err(e) => assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED),
        }
    }

    #[test]
    fn create_schema_returns_tag() {
        let (mut txn, env) = setup();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        match exec_create_schema(&mut cx, "s1", 10, false, &[]) {
            Ok(r) => assert_eq!(r.tag(), "CREATE SCHEMA"),
            Err(e) => panic!("unexpected error: {}", e.message),
        }
    }

    #[test]
    fn create_enum_returns_tag() {
        let (mut txn, env) = setup();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        // Oid 2200 is the `public` schema of a bootstrapped catalog; 10 is the bootstrap superuser.
        let spec = CreateEnumSpec {
            namespace: 2200,
            name: "mood".to_string(),
            owner: 10,
            labels: vec!["sad".to_string(), "ok".to_string()],
        };
        match exec_create_enum(&mut cx, &spec) {
            Ok(r) => assert_eq!(r.tag(), "CREATE TYPE"),
            Err(e) => panic!("unexpected error: {}", e.message),
        }
    }
}

pub(crate) fn validate_trigger_function(f: &pgarbor_catalog::model::Function) -> Result<()> {
    if f.kind != FuncKind::Function || f.ret != pgarbor_types::oids::TRIGGER
        || !(f.language == crate::plfunc::LANG_PLPGSQL || f.probin.is_some() || crate::contrib_triggers::is_contrib(f)) || f.retset || !f.args.is_empty()
    {
        return Err(PgError::unimplemented("EXE-35", "trigger function variant"));
    }
    Ok(())
}

fn lock_trigger_table(cx: &mut ExecContext, relation: Oid, mode: pgarbor_core::locks::LockMode) -> Result<()> {
    if !cx.txn.lock_relation(relation, mode, pgarbor_core::WaitPolicy::Block)? {
        return Err(crate::error::relation_lock_not_available(&relation.to_string()));
    }
    Ok(())
}

/// Lock the partitions under partitioned table `relation` when its trigger `name` is a row trigger, which has a
/// copy on each of them, or when `statement_too` (PG `renametrig` visits the partitions for every trigger).
fn lock_trigger_clones(cx: &mut ExecContext, relation: Oid, name: &str, statement_too: bool) -> Result<()> {
    let env = cx.se.env.clone();
    let snapshot = env.snapshot();
    let cloned = snapshot.is_partitioned(relation) && snapshot.triggers_of(relation).any(|t| (t.row || statement_too) && t.name == name);
    if cloned {
        crate::rel_locks::lock_descendants(cx, relation, pgarbor_core::locks::LockMode::AccessExclusive)?;
    }
    Ok(())
}

pub(crate) fn exec_trigger(cx: &mut ExecContext, command: &TriggerCommand) -> Result<ExecResult> {
    use pgarbor_catalog::model::DropBehavior;
    use pgarbor_core::locks::LockMode;

    let tag = command.tag();
    match command {
        TriggerCommand::Create(spec) => {
            let t = &spec.trigger;
            lock_trigger_table(cx, t.relation, LockMode::ShareRowExclusive)?;
            // A row trigger of a partitioned table is made on every partition too (PG `CreateTriggerFiringOn`).
            if t.row && cx.se.env.snapshot().is_partitioned(t.relation) {
                crate::rel_locks::lock_descendants(cx, t.relation, LockMode::ShareRowExclusive)?;
            }
            ddl_command(cx, tag, |ddl| {
                if let Some(f) = ddl.env()?.snapshot().function(t.function) {
                    validate_trigger_function(f)?;
                } else if t.function != crate::triggers::SUPPRESS_REDUNDANT_UPDATES_TRIGGER
                    && crate::tsvector_trigger::ConfigSource::of(t.function).is_none()
                {
                    return Err(unsupported_trigger("built-in trigger functions"));
                }
                ddl.create_trigger(spec).map(drop)
            })
        }
        TriggerCommand::Rename { relation, name, new_name } => {
            lock_trigger_table(cx, *relation, LockMode::AccessExclusive)?;
            lock_trigger_clones(cx, *relation, name, true)?;
            ddl_command(cx, tag, |ddl| ddl.rename_trigger(*relation, name, new_name).map(drop))
        }
        TriggerCommand::Drop { relation, name, if_exists, cascade } => {
            lock_trigger_table(cx, *relation, LockMode::AccessExclusive)?;
            lock_trigger_clones(cx, *relation, name, false)?;
            let behavior = if *cascade { DropBehavior::Cascade } else { DropBehavior::Restrict };
            ddl_command(cx, tag, |ddl| ddl.drop_trigger(*relation, name, *if_exists, behavior))
        }
    }
}
