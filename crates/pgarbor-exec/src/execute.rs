//! Statement execution entry points (ARCHITECTURE §10). Fully implemented, frozen (v1).
//!
//! ```text
//! execute(stmt, plan, cx)            one bound statement -> ExecResult
//! execute_with_channel(.., chan)     same, for COPY (needs a CopyChannel)
//! execute_plan(plan, cx)             a planned query/DML run to completion
//! open_plan (build.rs)               a resumable PlanStream (portals)
//! ```
//! ## Which statements the executor runs
//! * plannable (`BoundStatement::is_plannable()`): `Query`, `Insert`, `Update`, `Delete` need `plan` (the
//!   output of `pgarbor_plan::plan`); `CreateTableAs` needs the plan too.
//! * DDL: `Create*`, `AlterTable`, `Alter`, `Drop*`, `Truncate`, `Comment`, `Grant*`, `Revoke*`,
//!   `ReassignOwned`, `DropOwned`, `RefreshMatView`.
//! * utility: `Lock`, `Do`, `Call`, `Maintenance`, `Explain`, `Copy`, `Empty`, `Noop`.
//! * `Copy` needs a [`CopyChannel`] for STDIN/STDOUT endpoints ([`NoCopyChannel`] raises 0A000).
//! * SESSION statements are NOT executed here and return XX000 `statement {tag} must be executed by the
//!   session layer`: `Transaction`, `Set`, `SetRole`, `SetSessionAuthorization`, `Reset`, `Show`, `Prepare`,
//!   `Execute`, `Deallocate`, `Discard`, `Listen`, `Unlisten`, `Notify`.
use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{Plan, PlanKind};
use pgarbor_sql::ir::BoundStatement;

use crate::build::open_plan;
use crate::context::ExecContext;
use crate::copy::CopyChannel;
use crate::result::ExecResult;
use crate::{ctas, ddl_alter, ddl_drop, ddl_objects, ddl_table, explain_exec, utility};

/// Run a planned statement to completion and shape the result: `Rows` for queries and DML with
/// RETURNING (tag from the stream), `Command` for DML without RETURNING.
pub fn execute_plan(plan: &Plan, cx: &mut ExecContext) -> Result<ExecResult> {
    if std::mem::take(&mut cx.stmt.for_cursor) {
        use crate::cursors::Source;
        let source = if crate::build::plan_writes(plan) {
            Source::unstarted(plan, cx)
        } else {
            let mut stream = open_plan(plan, cx)?;
            stream.suspend(plan, cx)?;
            Source::query(stream, cx)
        };
        cx.stmt.cursor_source = Some(source);
        return Ok(ExecResult::Rows { desc: plan.output.clone(), rows: Vec::new(), tag: "SELECT 0".to_string() });
    }
    // Only the client's own query has the outlet: what this one calls finds none.
    let outlet = cx.stmt.outlet.take();
    let mut stream = open_plan(plan, cx)?;
    let rows = match outlet {
        Some(outlet) if matches!(plan.kind, PlanKind::Select) && !crate::build::plan_writes(plan) => {
            crate::outlet::fetch_through(&mut stream, cx, None, &outlet)?
        }
        _ => stream.fetch(cx, None)?,
    };
    let tag = stream.command_tag();
    let has_result = matches!(plan.kind, PlanKind::Select) || !plan.output.is_empty();
    if has_result {
        Ok(ExecResult::Rows { desc: plan.output.clone(), rows, tag })
    } else {
        Ok(ExecResult::Command { tag })
    }
}

fn unwrap_domain_base(snap: &pgarbor_catalog::CatalogSnapshot, mut oid: pgarbor_common::Oid) -> pgarbor_common::Oid {
    for _ in 0..32 {
        match snap.type_obj(oid).map(|t| &t.def) {
            Some(pgarbor_catalog::model::TypeDef::Domain { base, .. }) => oid = base.oid,
            _ => break,
        }
    }
    oid
}

fn is_text_base_type(snap: &pgarbor_catalog::CatalogSnapshot, oid: pgarbor_common::Oid) -> bool {
    // Excludes "char" (OID 18); only variable/blank-padded text, name, and citext may hold text mask outputs.
    let base = unwrap_domain_base(snap, oid);
    if matches!(
        base,
        pgarbor_types::oids::TEXT | pgarbor_types::oids::VARCHAR | pgarbor_types::oids::BPCHAR | pgarbor_types::oids::NAME
    ) {
        return true;
    }
    snap.type_obj(base).is_some_and(|t| {
        t.name == "citext" && matches!(&t.def, pgarbor_catalog::model::TypeDef::Base(b) if b.category == b'S')
    })
}

/// Return `true` when `mask` has an active non-`Keep` policy targeting `col`.
pub(crate) fn is_column_masked(
    mask: &crate::context::MaskConfig,
    col: &pgarbor_plan::plan::ColumnDesc,
    cx: &ExecContext,
) -> bool {
    use pgarbor_catalog::masking::MaskRule;
    if mask.registry.policies().is_empty() || col.table_oid == 0 || col.column_attnum <= 0 {
        return false;
    }
    let snap = cx.se.env.snapshot();
    let Some(rel) = snap.relation(col.table_oid) else { return false };
    let schema = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or("public");
    let Some(col_name) = rel.column(col.column_attnum).map(|c| c.name.as_str()) else { return false };
    mask.registry.policy_for(schema, &rel.name, col_name).is_some_and(|p| {
        p.should_mask(&mask.role, &mask.branch) && p.rule != MaskRule::Keep
    })
}

/// Apply dynamic masking policies to query output rows using `ColumnDesc::{table_oid, column_attnum}`.
///
/// Validates active keyed policies (`22023` empty salt) and non-text rules (`42804`) before any
/// empty-row short-circuit. `Keep` and `Nullify` apply to all types; text-producing rules require a
/// text base type (`TEXT`, `VARCHAR`, `BPCHAR`, `NAME`, unwrapping domains, excluding `"char"`).
pub(crate) fn apply_result_masking(
    mask: &crate::context::MaskConfig,
    desc: &[pgarbor_plan::plan::ColumnDesc],
    rows: &mut [Vec<pgarbor_types::Datum>],
    cx: &ExecContext,
) -> Result<()> {
    use pgarbor_catalog::masking::{MaskContext, MaskRule};
    use pgarbor_common::SqlState;
    use pgarbor_types::Datum;

    if mask.registry.policies().is_empty() {
        return Ok(());
    }
    let snap = cx.se.env.snapshot();
    let mctx = MaskContext::new(&mask.role, &mask.branch, &mask.salt);
    let mut targets: Vec<Option<(String, String, String, MaskRule)>> = Vec::with_capacity(desc.len());
    let mut any = false;
    for col in desc {
        let mut resolved = None;
        if col.table_oid != 0 && col.column_attnum > 0
            && let Some(rel) = snap.relation(col.table_oid) {
                let schema = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or("public");
                if let Some(col_name) = rel.column(col.column_attnum).map(|c| c.name.as_str())
                    && let Some(policy) = mask.registry.policy_for(schema, &rel.name, col_name)
                        && policy.should_mask(mctx.role, mctx.branch) {
                            if policy.rule.is_keyed() && mask.salt.is_empty() {
                                return Err(PgError::new(
                                    SqlState::INVALID_PARAMETER_VALUE,
                                    format!("masking rule {:?} requires a non-empty HMAC salt", policy.rule),
                                ));
                            }
                            if !matches!(policy.rule, MaskRule::Keep | MaskRule::Nullify)
                                && !is_text_base_type(snap, col.type_id.oid)
                            {
                                return Err(PgError::new(
                                    SqlState::DATATYPE_MISMATCH,
                                    format!(
                                        "masking rule {:?} cannot be applied to non-text column \"{}.{}.{}\"",
                                        policy.rule, schema, rel.name, col_name
                                    ),
                                ));
                            }
                            if policy.rule != MaskRule::Keep {
                                resolved = Some((schema.to_owned(), rel.name.clone(), col_name.to_owned(), policy.rule));
                            }
                        }
            }
        any |= resolved.is_some();
        targets.push(resolved);
    }
    if !any || rows.is_empty() {
        return Ok(());
    }
    let io_ctx = cx.se.io_ctx();
    for row in rows {
        for (idx, cell) in row.iter_mut().enumerate() {
            let Some(Some((schema, table, col_name, rule))) = targets.get(idx) else { continue };
            if *rule == MaskRule::Nullify {
                *cell = Datum::Null;
                continue;
            }
            let raw = match cell {
                Datum::Null => None,
                ref d => pgarbor_types::io::output_opt(&io_ctx, desc[idx].type_id, d)?,
            };
            let masked = mask.registry.apply_column_salted_checked(
                schema,
                table,
                col_name,
                mctx,
                raw.as_deref(),
            )?;
            *cell = match masked {
                None => Datum::Null,
                Some(s) => Datum::Text(s),
            };
        }
    }
    Ok(())
}

/// A [`CopyChannel`] for sessions without a client COPY endpoint: any attempt to use it raises 0A000
/// (`COPY ... STDIN/STDOUT` needs `Session::set_copy_channel`; COPY to/from a server file never
/// touches the channel).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoCopyChannel;

/// Run VACUUM, ANALYZE, CLUSTER or REINDEX. They change nothing `pg_dump` shows, so PG allows them in a
/// read-only transaction (utility.c `ClassifyUtilityCommandAsReadOnly`).
fn maintain(cx: &mut ExecContext, command: impl FnOnce(&mut ExecContext) -> Result<ExecResult>) -> Result<ExecResult> {
    let outer = cx.txn.set_temp_writes(true);
    let result = command(cx);
    cx.txn.set_temp_writes(outer);
    result
}

fn no_channel() -> PgError {
    PgError::new(
        pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
        "COPY FROM STDIN / TO STDOUT requires a COPY channel in this session",
    )
    .with_hint("Install one with Session::set_copy_channel, or use the wire protocol.")
}

impl CopyChannel for NoCopyChannel {
    fn start(&mut self, _direction: pgarbor_sql::ir::CopyDirection, _binary: bool, _columns: usize) -> Result<()> {
        Err(no_channel())
    }
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Err(no_channel())
    }
    fn write_chunk(&mut self, _data: &[u8]) -> Result<()> {
        Err(no_channel())
    }
}

/// Execute one bound statement (module docs). `COPY ... STDIN/STDOUT` fails with 0A000 because there is
/// no channel; use [`execute_with_channel`].
pub fn execute(stmt: &BoundStatement, plan: Option<&Plan>, cx: &mut ExecContext) -> Result<ExecResult> {
    let mut chan = NoCopyChannel;
    execute_with_channel(stmt, plan, cx, &mut chan)
}

fn need_plan<'p>(plan: Option<&'p Plan>, what: &str) -> Result<&'p Plan> {
    plan.ok_or_else(|| PgError::internal(format!("{what} requires a plan")))
}

/// [`execute`] with a COPY channel.
pub fn execute_with_channel(
    stmt: &BoundStatement,
    plan: Option<&Plan>,
    cx: &mut ExecContext,
    chan: &mut dyn CopyChannel,
) -> Result<ExecResult> {
    prevent_in_read_only(stmt, cx)?;
    // A statement a function runs fires its triggers for itself, not for the query that called the function.
    let outer = cx.stmt.trigger_stats.take();
    let done = crate::event_trigger::around(cx, stmt, |cx| dispatch(stmt, plan, cx, chan));
    cx.stmt.trigger_stats = outer;
    done
}

/// PG `ProcessUtility` (`PreventCommandIfReadOnly`): a statement that changes the schema, ownership or privileges
/// is refused in a read-only transaction before it locks, looks up or fires anything.
fn prevent_in_read_only(stmt: &BoundStatement, cx: &ExecContext) -> Result<()> {
    use BoundStatement as S;
    match stmt {
        S::Truncate(_) | S::CreateSchema { .. } | S::CreateTable(_) | S::CreateIndex(_) | S::CreateView(_)
        | S::CreateSequence(_) | S::CreateEnum(_) | S::CreateDomain(_) | S::CreateComposite(_) | S::Trigger(_)
        | S::CreateFunction(_) | S::CreateRole(_) | S::CreateDatabase(_) | S::AlterTable(_) | S::Alter(_)
        | S::Drop(_) | S::CreateTablespace(_) | S::DropTablespace { .. } | S::DropDatabase { .. }
        | S::Comment { .. } | S::LargeObject { .. } | S::Ext(_) | S::Grant { .. } | S::GrantRole(_)
        | S::AlterDefaultPrivileges(_) | S::ParameterGrant(_) | S::RevokeRole { .. } | S::ReassignOwned { .. }
        | S::DropOwned { .. } | S::RefreshMatView { .. } | S::Policy(_) | S::Rule(_) => {
            cx.txn.check_writable(&stmt.tag())
        }
        _ => Ok(()),
    }
}

fn dispatch(
    stmt: &BoundStatement,
    plan: Option<&Plan>,
    cx: &mut ExecContext,
    chan: &mut dyn CopyChannel,
) -> Result<ExecResult> {
    use BoundStatement as S;
    match stmt {
        S::Empty => Ok(ExecResult::Empty),
        S::Noop { tag, notices } => {
            for n in notices {
                cx.notice(n.clone());
            }
            Ok(ExecResult::command(tag.clone()))
        }
        S::Query(_) | S::Insert(_) | S::Update(_) | S::Delete(_) | S::Merge(_) => execute_plan(need_plan(plan, &stmt.tag())?, cx),
        S::CreateTableAs(b) => ctas::exec_create_table_as(cx, b, plan),
        S::Truncate(t) => ddl_drop::exec_truncate(cx, t),
        S::CreateSchema { name, owner, if_not_exists, elements } => {
            ddl_objects::exec_create_schema(cx, name, *owner, *if_not_exists, elements)
        }
        S::CreateTable(spec) => ddl_table::exec_create_table(cx, spec),
        S::CreateIndex(spec) => ddl_objects::exec_create_index(cx, spec),
        S::CreateView(v) => ddl_objects::exec_create_view(cx, v),
        S::CreateSequence(spec) => ddl_objects::exec_create_sequence(cx, spec),
        S::CreateEnum(spec) => ddl_objects::exec_create_enum(cx, spec),
        S::CreateDomain(spec) => ddl_objects::exec_create_domain(cx, spec),
        S::CreateComposite(spec) => ddl_objects::exec_create_composite(cx, spec),
        S::Trigger(t) => ddl_objects::exec_trigger(cx, t),
        S::CreateFunction(f) => ddl_objects::exec_create_function(cx, f),
        S::CreateRole(spec) => ddl_objects::exec_create_role(cx, spec),
        S::CreateDatabase(d) => ddl_objects::exec_create_database(cx, d),
        S::AlterTable(a) => ddl_table::exec_alter_table(cx, a),
        S::Alter(a) => ddl_alter::exec_alter(cx, a),
        S::Drop(d) => ddl_drop::exec_drop(cx, d),
        S::CreateTablespace(t) => crate::tablespace::exec_create_tablespace(cx, t),
        S::DropTablespace { name, if_exists } => crate::tablespace::exec_drop_tablespace(cx, name, *if_exists),
        S::DropDatabase { name, if_exists, force } => ddl_drop::exec_drop_database(cx, name, *if_exists, *force),
        S::Comment { addr, text } => ddl_objects::exec_comment(cx, addr, text.as_deref()),
        S::LargeObject { oid, change } => crate::large_object::exec_ddl(cx, *oid, change),
        S::Ext(e) => crate::ddl_ext::exec_ext(cx, e),
        S::Grant { specs, revoke, .. } => ddl_objects::exec_grant(cx, specs, *revoke),
        S::GrantRole(specs) => ddl_objects::exec_grant_role(cx, specs),
        S::AlterDefaultPrivileges(spec) => ddl_objects::exec_alter_default_privileges(cx, spec),
        S::ParameterGrant(grant) => ddl_objects::exec_parameter_grant(cx, grant),
        S::RevokeRole { specs, option, cascade } => {
            ddl_objects::exec_revoke_role(cx, specs, *option, *cascade)
        }
        S::ReassignOwned { old_roles, new_owner } => ddl_drop::exec_reassign_owned(cx, old_roles, *new_owner),
        S::DropOwned { roles, cascade } => ddl_drop::exec_drop_owned(
            cx,
            roles,
            if *cascade { pgarbor_catalog::DropBehavior::Cascade } else { pgarbor_catalog::DropBehavior::Restrict },
        ),
        S::RefreshMatView { view, with_data, concurrently } => {
            ddl_objects::exec_refresh_matview(cx, *view, *with_data, *concurrently)
        }
        S::Vacuum(v) => maintain(cx, |cx| crate::analyze::exec_vacuum(cx, v)),
        S::Maintenance { kind, targets, tablespace } => maintain(cx, |cx| utility::exec_maintenance(cx, *kind, targets, tablespace.as_deref())),
        S::Lock(l) => utility::exec_lock(cx, l),
        S::SetConstraints(set) => {
            crate::after::set_constraints(cx, set)?;
            Ok(ExecResult::Command { tag: stmt.tag() })
        }
        S::Policy(p) => crate::ddl_rewrite::exec_policy(cx, p),
        S::Rule(r) => crate::ddl_rewrite::exec_rule(cx, r),
        S::Rewritten(r) => crate::rewritten::execute(cx, r),
        S::Do(d) => utility::exec_do(cx, d),
        S::Call(c) => utility::exec_call(cx, c),
        S::Explain(e) => explain_exec::exec_explain(cx, e),
        S::Copy(c) => crate::copy::execute_copy(cx, c, plan, chan),
        S::Transaction(_)
        | S::Set(_)
        | S::AlterSystem { .. }
        | S::SetRole { .. }
        | S::SetSessionAuthorization { .. }
        | S::Reset(_)
        | S::Show(_)
        | S::Prepare(_)
        | S::Execute(_)
        | S::Deallocate(_)
        | S::Discard(_)
        | S::Load(_)
        | S::Listen(_)
        | S::Unlisten(_)
        | S::Notify { .. } => Err(PgError::internal(format!(
            "statement {} must be executed by the session layer",
            stmt.tag()
        ))),
    }
}

#[cfg(test)]
mod masking_tests {
    use super::*;
    use crate::context::{MaskConfig, NoGuc, NoServices, SessionEnv};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::masking::{MaskContext, MaskPolicy, MaskRegistry, MaskRule};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_common::SqlState;
    use pgarbor_plan::plan::{ColumnDesc, NodeKind, Plan, PlanNode, ResultNode};
    use pgarbor_types::{Datum, IoConfig, TypeId};
    use std::cell::Cell;
    use std::rc::Rc;

    fn setup_users() -> (crate::memtxn::MemTxn, pgarbor_catalog::CatalogEnv, Vec<ColumnDesc>) {
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "users".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![
                ColumnSpec::new("id", TypeId::INT4),
                ColumnSpec::new("email", TypeId::TEXT),
                ColumnSpec::new("secret", TypeId::TEXT),
                ColumnSpec::new("note", TypeId::TEXT),
            ],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ())).expect("create users");
        let oid = env.snapshot().user_relations().find(|r| r.name == "users").expect("users").oid;
        let desc = vec![
            ColumnDesc { name: "id".into(), type_id: TypeId::INT4, table_oid: oid, column_attnum: 1 },
            ColumnDesc { name: "email".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 2 },
            ColumnDesc { name: "secret".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 3 },
            ColumnDesc { name: "note".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 4 },
            ColumnDesc { name: "expr".into(), type_id: TypeId::TEXT, table_oid: 0, column_attnum: 0 },
        ];
        (crate::memtxn::MemTxn::new(), env, desc)
    }

    fn plan_for(desc: Vec<ColumnDesc>, row: Vec<pgarbor_sql::ir::BoundExpr>) -> Plan {
        let root = PlanNode::new(
            NodeKind::Result(ResultNode { exprs: row, one_time_filter: None, unscanned: Vec::new() }),
            Vec::new(),
        );
        Plan {
            kind: PlanKind::Select,
            root,
            subplans: Vec::new(),
            ctes: Vec::new(),
            output: desc,
            param_types: Vec::new(),
            view_access: Vec::new(),
            depends_on_role: false,
            deps: Default::default(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            catalog_version: pgarbor_catalog::CatalogVersion::ZERO,
        }
    }

    fn sample_row(email: Option<&str>) -> Vec<pgarbor_sql::ir::BoundExpr> {
        use pgarbor_sql::ir::BoundExpr;
        let text = |s: Option<&str>| match s {
            Some(v) => BoundExpr::constant(Datum::Text(v.to_string()), TypeId::TEXT),
            None => BoundExpr::null(TypeId::TEXT),
        };
        vec![
            BoundExpr::constant(Datum::Int4(42), TypeId::INT4),
            text(email),
            text(Some("top-secret")),
            text(Some("keep-me")),
            text(Some("computed")),
        ]
    }

    #[test]
    fn execute_plan_leaves_rows_unchanged_without_mask_config() {
        let (mut kv, env, desc) = setup_users();
        let guc = NoGuc;
        let svc = NoServices;
        let rng = Cell::new(1);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut kv, se);
        let plan = plan_for(desc, sample_row(Some("alice@example.com")));
        let ExecResult::Rows { rows, .. } = execute_plan(&plan, &mut cx).expect("execute") else {
            panic!("expected rows");
        };
        assert_eq!(
            rows,
            vec![vec![
                Datum::Int4(42),
                Datum::Text("alice@example.com".into()),
                Datum::Text("top-secret".into()),
                Datum::Text("keep-me".into()),
                Datum::Text("computed".into()),
            ]]
        );
    }

    #[test]
    fn execute_plan_masks_deterministically_preserves_nulls_and_checks_empty_salt() {
        let (mut kv, env, desc) = setup_users();
        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "users", "email", MaskRule::SaltedEmail)
                .with_exempt_role("admin"),
        );
        reg.register(MaskPolicy::new("public", "users", "secret", MaskRule::Redact));
        reg.register(MaskPolicy::new("public", "users", "note", MaskRule::Keep));
        reg.register(MaskPolicy::new("public", "users", "id", MaskRule::Keep));

        let guc = NoGuc;
        let svc = NoServices;
        let rng = Cell::new(1);
        let cfg = MaskConfig {
            registry: reg.clone(),
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"exec-salt".to_vec(),
        };
        let expected_email = reg
            .apply_column_salted_checked(
                "public",
                "users",
                "email",
                MaskContext::new("analyst", "main", b"exec-salt"),
                Some("alice@example.com"),
            )
            .unwrap()
            .unwrap();

        let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut kv, se);
        cx.stmt.masking = Some(Rc::new(cfg.clone()));

        let plan = plan_for(desc.clone(), sample_row(Some("alice@example.com")));
        let ExecResult::Rows { rows, .. } = execute_plan(&plan, &mut cx).expect("masked") else {
            panic!("expected rows");
        };
        assert_eq!(rows[0][0], Datum::Int4(42));
        assert_eq!(rows[0][1], Datum::Text(expected_email.clone()));
        assert_eq!(rows[0][2], Datum::Text("[REDACTED]".into()));
        assert_eq!(rows[0][3], Datum::Text("keep-me".into()));
        assert_eq!(rows[0][4], Datum::Text("computed".into()));

        // NULL value stays NULL (not turned into a token).
        let null_plan = plan_for(desc.clone(), sample_row(None));
        let ExecResult::Rows { rows: null_rows, .. } = execute_plan(&null_plan, &mut cx).expect("null row") else {
            panic!("expected rows");
        };
        assert_eq!(null_rows[0][1], Datum::Null);

        // Exempt role sees plaintext even with empty salt.
        cx.stmt.masking = Some(Rc::new(MaskConfig {
            registry: reg.clone(),
            role: "admin".into(),
            branch: "main".into(),
            salt: Vec::new(),
        }));
        let ExecResult::Rows { rows: admin_rows, .. } = execute_plan(&plan, &mut cx).expect("admin") else {
            panic!("expected rows");
        };
        assert_eq!(admin_rows[0][1], Datum::Text("alice@example.com".into()));

        // Empty salt on non-exempt keyed rule returns 22023 (including on NULL).
        cx.stmt.masking = Some(Rc::new(MaskConfig {
            registry: reg,
            role: "analyst".into(),
            branch: "main".into(),
            salt: Vec::new(),
        }));
        let err = execute_plan(&plan, &mut cx).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        let null_err = execute_plan(&plan, &mut cx).unwrap_err();
        assert_eq!(null_err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    }

    #[test]
    fn masking_enforces_type_contract_and_validates_on_zero_rows() {
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "typed_mask".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![
                ColumnSpec::new("id", TypeId::INT4),
                ColumnSpec::new("ch", TypeId::new(pgarbor_types::oids::CHAR, -1)),
                ColumnSpec::new("txt", TypeId::TEXT),
            ],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ())).expect("create");
        let oid = env.snapshot().user_relations().find(|r| r.name == "typed_mask").expect("typed_mask").oid;
        let desc = vec![
            ColumnDesc { name: "id".into(), type_id: TypeId::INT4, table_oid: oid, column_attnum: 1 },
            ColumnDesc { name: "ch".into(), type_id: TypeId::new(pgarbor_types::oids::CHAR, -1), table_oid: oid, column_attnum: 2 },
            ColumnDesc { name: "txt".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 3 },
        ];
        let mut kv = crate::memtxn::MemTxn::new();
        let (guc, svc, rng) = (NoGuc, NoServices, Cell::new(1));
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &svc, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut kv, se);
        let row_plan = plan_for(
            desc.clone(),
            vec![
                pgarbor_sql::ir::BoundExpr::constant(Datum::Int4(7), TypeId::INT4),
                pgarbor_sql::ir::BoundExpr::constant(Datum::Char(b'x'), TypeId::new(pgarbor_types::oids::CHAR, -1)),
                pgarbor_sql::ir::BoundExpr::constant(Datum::Text("hi".into()), TypeId::TEXT),
            ],
        );

        // Nullify works on INT4.
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "typed_mask", "id", MaskRule::Nullify));
        cx.stmt.masking = Some(Rc::new(MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: Vec::new() }));
        let ExecResult::Rows { rows, .. } = execute_plan(&row_plan, &mut cx).expect("nullify int4") else { panic!("rows") };
        assert_eq!(rows[0][0], Datum::Null);
        assert_eq!(rows[0][2], Datum::Text("hi".into()));

        // Text-producing rule on INT4 -> 42804 (even on 0 rows).
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "typed_mask", "id", MaskRule::Redact));
        let cfg = MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: b"s".to_vec() };
        assert_eq!(apply_result_masking(&cfg, &desc, &mut [], &cx).unwrap_err().sqlstate, SqlState::DATATYPE_MISMATCH);

        // Text-producing rule on "char" (OID 18) -> 42804.
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "typed_mask", "ch", MaskRule::Redact));
        let cfg = MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: b"s".to_vec() };
        assert_eq!(apply_result_masking(&cfg, &desc, &mut [], &cx).unwrap_err().sqlstate, SqlState::DATATYPE_MISMATCH);

        // Empty salt on keyed TEXT policy fails with 22023 even with 0 rows.
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "typed_mask", "txt", MaskRule::SaltedHash));
        let cfg = MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: Vec::new() };
        assert_eq!(apply_result_masking(&cfg, &desc, &mut [], &cx).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    }

    #[test]
    fn masking_allows_citext_base_type() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let citext_oid = 25000;
        let mut data = env.snapshot().data().clone();
        data.types.insert(
            citext_oid,
            pgarbor_catalog::model::TypeObj {
                oid: citext_oid,
                name: "citext".into(),
                namespace: 2200,
                owner: 10,
                array_type: 0,
                array_type_name: None,
                def: pgarbor_catalog::model::TypeDef::Base(Box::new(pgarbor_catalog::model::BaseTypeDef {
                    input: 0,
                    output: 0,
                    receive: 0,
                    send: 0,
                    input_symbol: "textin".into(),
                    output_symbol: "textout".into(),
                    receive_symbol: "textrecv".into(),
                    send_symbol: "textsend".into(),
                    typmod_in: 0,
                    typmod_out: 0,
                    analyze: 0,
                    subscript: 0,
                    len: -1,
                    byval: false,
                    category: b'S',
                    preferred: false,
                    delim: b',',
                    elem: 0,
                    align: b'i',
                    storage: b'x',
                    collation: 100,
                    default: None,
                })),
                acl: None,
            },
        );
        let snap = pgarbor_catalog::CatalogSnapshot::build(env.snapshot().version(), data).expect("build snap");
        assert!(is_text_base_type(&snap, citext_oid));
        assert!(!is_text_base_type(&snap, pgarbor_types::oids::CHAR));
        assert!(!is_text_base_type(&snap, pgarbor_types::oids::INT4));
    }
}
