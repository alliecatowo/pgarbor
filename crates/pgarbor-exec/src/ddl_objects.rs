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
use pgarbor_catalog::ddl::spec::{CreateCompositeSpec, CreateDomainSpec, CreateEnumSpec, CreateSequenceSpec, IndexSpec};
use pgarbor_catalog::model::{FuncKind, Persistence};
use pgarbor_catalog::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_catalog::search_path::{SearchPath, SearchPathItem};
use pgarbor_sql::ir::{BoundCreateFunction, BoundCreateView, TriggerCommand};
use pgarbor_sql::RawStatement;

use crate::ddl_driver::{lock_new_name, parallel_create_composite, parallel_create_enum, parallel_create_index, with_parallel_create_type, with_parallel_ddl};
use crate::context::ExecContext;
use crate::ddl_driver::{run_ddl, LatestCatalog};
use crate::runtime::{Executor, Runtime};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_sql::ir::{BoolExpr, BoolOp, BoundExpr, CaseExpr, ExprKind};
use pgarbor_types::Datum;
use crate::error::is_catalog_retry;
use crate::ddl_followup::run_followups;
use crate::result::ExecResult;
use crate::spi;

#[path = "ddl_objects_grants.rs"]
mod ddl_objects_grants;

pub(crate) use ddl_objects_grants::routine_config;
pub use ddl_objects_grants::{exec_alter_default_privileges, exec_comment, exec_create_database, exec_create_role, exec_grant, exec_grant_role, exec_parameter_grant, exec_refresh_matview, exec_revoke_role, pristine_database, TEMPLATE1_DATABASE};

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
    let parallel = parallel_create_composite(cx, spec)?;
    with_parallel_create_type(cx, parallel, spec.namespace, &spec.name, |cx| ddl_command(cx, "CREATE TYPE", |ddl| ddl.create_composite(spec)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use pgarbor_catalog::CatalogEnv;
    use pgarbor_sql::ir::BoundCreateDatabase;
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
