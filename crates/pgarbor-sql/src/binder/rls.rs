//! Row-level security (amendment pgarbor-sql-rewrite-rls-merge). PG references: `rewrite/rowsecurity.c`
//! (`get_row_security_policies`, `add_security_quals`, `add_with_check_options`), `utils/misc/rls.c`
//! (`check_enable_rls`).
//!
//! Policies are applied at bind time, for the current user of the statement's `CatalogEnv`:
//! * a table read in FROM is replaced by `(SELECT <all columns> FROM t WHERE <security quals>)`
//!   ([`wrap_select`]), so the policy quals run below every user qual;
//! * UPDATE/DELETE targets get their command's USING quals (and the SELECT ones when the statement
//!   reads the table) in front of the WHERE clause ([`target_quals`]);
//! * INSERT/UPDATE targets get `WITH CHECK` options ([`target_wcos`]) enforced by the executor.
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::{Policy, RelKind};
use pgarbor_catalog::{CatalogEnv, Relation};
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::TypeId;

use super::context::{Binder, ExprCtx};
use pgarbor_catalog::StoredExpr;
use super::rule_walk::walk_expr;
use super::stored::{bind_stored_expr, virtual_generation_exprs};
use crate::diag::ExprClause;
use pgarbor_catalog::row_security;
use crate::ir::{
    AccessNeeded, BoolExpr, BoolOp, BoundExpr, BoundQuery, BoundSelect, ColumnOrigin, DistinctSpec, ExprKind,
    FromItem, GroupBy, OutputColumn, QueryBody, RangeEntry, RangeKind, RowExpr, TargetEntry, TargetWco, WcoKind,
};

/// Whether policies apply to a relation for a role (shared with `row_security_active`).
pub use row_security::enabled;

/// The statement command a policy set is selected for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RlsCmd {
    Select,
    Insert,
    Update,
    Delete,
}

impl RlsCmd {
    fn matches(self, polcmd: u8) -> bool {
        polcmd == b'*'
            || matches!((self, polcmd), (RlsCmd::Select, b'r') | (RlsCmd::Insert, b'a') | (RlsCmd::Update, b'w') | (RlsCmd::Delete, b'd'))
    }
}

/// PG `check_enable_rls`: true when policies apply to `rel` for the current user (or the role relations are
/// checked as). With `row_security = off` a relation that would be affected raises 42501.
pub fn rls_active(b: &Binder, rel: &Relation) -> Result<bool> {
    let env = b.env;
    // Set whoever the role is: another one may be subject to the policies.
    if row_security::secured(rel) {
        b.depends_on_role.set(true);
    }
    let user = b.check_as.unwrap_or_else(|| env.current_user());
    if !enabled(env, rel, user)? {
        return Ok(false);
    }
    if !env.row_security() {
        let owner = RoleGraph::build(env.snapshot(), env.database())?.has_privs_of_role(user, rel.owner)?;
        let mut e = PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("query would be affected by row-level security policy for table \"{}\"", rel.name),
        );
        if owner {
            e = e.with_hint("To disable the policy for the table's owner, use ALTER TABLE NO FORCE ROW LEVEL SECURITY.");
        }
        return Err(e);
    }
    Ok(true)
}

/// Policies of `rel` for `cmd` that apply to the current user, split (permissive, restrictive), each
/// sorted by name (PG reads pg_policy through its (polrelid, polname) index).
fn policies_for<'r>(b: &Binder, rel: &'r Relation, cmd: RlsCmd) -> Result<(Vec<&'r Policy>, Vec<&'r Policy>)> {
    let env = b.env;
    let user = b.check_as.unwrap_or_else(|| env.current_user());
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let mut perm: Vec<&Policy> = Vec::new();
    let mut restr: Vec<&Policy> = Vec::new();
    for p in &rel.policies {
        if !cmd.matches(p.cmd) {
            continue;
        }
        let applies = p.roles.is_empty()
            || p.roles.contains(&0)
            || p.roles.iter().map(|r| graph.has_privs_of_role(user, *r)).collect::<Result<Vec<bool>>>()?.into_iter().any(|x| x);
        if !applies {
            continue;
        }
        if p.permissive {
            perm.push(p);
        } else {
            restr.push(p);
        }
    }
    // PG keeps the policies of a relation by descending name (`RelationBuildRowSecurity` prepends each one it reads in
    // name order); only the restrictive ones are sorted by name again.
    perm.sort_by(|a, b| b.name.cmp(&a.name));
    restr.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((perm, restr))
}

fn policy_ctx() -> ExprCtx {
    ExprCtx {
        clause: ExprClause::PolicyExpression,
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: true,
        columns_ok: true,
    }
}

/// Bind a stored policy expression over the table (`Column{0, 1, attnum}`). A VIRTUAL generated column is its expression.
/// PG `fireRIRrules`: the sub-selects of a policy may read the table itself only while the policies that then apply
/// have none.
fn bind_policy_expr(b: &mut Binder, rel: &Relation, stored: &StoredExpr) -> Result<BoundExpr> {
    let recursion = || {
        PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("infinite recursion detected in policy for relation \"{}\"", rel.name),
        )
    };
    let open = b.expanding_policies.iter().filter(|oid| **oid == rel.oid).count();
    if open > 1 {
        return Err(recursion());
    }
    // PG refuses the sub-select of a table that is open already before it looks into it, so no view that the
    // sub-select names is expanded first.
    let ctx = ExprCtx { sublinks_ok: open == 0, ..policy_ctx() };
    b.expanding_policies.push(rel.oid);
    let bound = bind_stored_expr(b, stored, rel.oid, ctx);
    b.expanding_policies.pop();
    let mut e = bound.map_err(|e| {
        if open > 0 && e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED && e.message.starts_with("cannot use subquery in ") {
            recursion()
        } else {
            e
        }
    })?;
    compute_virtual_columns(b, rel, &mut e)?;
    if e.ty.oid == pgarbor_types::oids::BOOL {
        Ok(e)
    } else {
        super::coerce::coerce_to_boolean(b, &super::context::BoundArg::new(e, None), "POLICY")
    }
}

/// The rows that a policy is checked against have no value in their VIRTUAL columns: replace each read of one by its
/// generation expression (PG `expand_generated_columns_in_expr`).
fn compute_virtual_columns(b: &mut Binder, rel: &Relation, e: &mut BoundExpr) -> Result<()> {
    let generated = virtual_generation_exprs(b, rel.oid, 1)?;
    if generated.is_empty() {
        return Ok(());
    }
    // The value of the column in `slot`, for an expression `depth` query levels below the policy.
    let read = |slot: usize, depth: u32| -> Result<BoundExpr> {
        let column = &rel.columns[slot];
        if column.dropped {
            return Ok(BoundExpr::null(TypeId::TEXT));
        }
        match generated.iter().find(|(at, _)| *at == slot) {
            Some((_, value)) => value.clone().transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind {
                    c.levels_up += depth;
                }
                Ok(e)
            }),
            None => Ok(BoundExpr::column(depth, 1, slot as i16 + 1, column.type_id)),
        }
    };
    walk_expr(e, 0, &mut |e, depth| {
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        if c.levels_up != depth || c.attnum < 0 {
            return Ok(false);
        }
        if c.attnum == 0 {
            let args = (0..rel.columns.len()).map(|slot| read(slot, depth)).collect::<Result<Vec<_>>>()?;
            let names = rel.columns.iter().map(|c| c.name.clone()).collect();
            *e = BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false })), e.ty);
            return Ok(true);
        }
        let slot = c.attnum as usize - 1;
        if generated.iter().any(|(at, _)| *at == slot) {
            *e = read(slot, depth)?;
        }
        Ok(true)
    })
}

fn or_all(mut parts: Vec<BoundExpr>) -> BoundExpr {
    if parts.len() == 1 {
        if let Some(p) = parts.pop() {
            return p;
        }
    }
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Or, args: parts })), TypeId::BOOL)
}

/// PG `add_security_quals`: restrictive USING quals (name order), then the OR of the permissive ones;
/// no permissive policy = a single FALSE.
fn security_quals(b: &mut Binder, rel: &Relation, cmd: RlsCmd, out: &mut Vec<BoundExpr>) -> Result<()> {
    let (perm, restr) = policies_for(b, rel, cmd)?;
    let mut permissive: Vec<BoundExpr> = Vec::new();
    for p in perm {
        if let Some(u) = &p.using {
            permissive.push(bind_policy_expr(b, rel, u)?);
        }
    }
    if permissive.is_empty() {
        out.push(BoundExpr::bool_const(false));
        return Ok(());
    }
    for p in restr {
        if let Some(u) = &p.using {
            let q = bind_policy_expr(b, rel, u)?;
            if !out.contains(&q) {
                out.push(q);
            }
        }
    }
    let combined = or_all(permissive);
    if !out.contains(&combined) {
        out.push(combined);
    }
    Ok(())
}

/// PG `add_with_check_options`.
fn with_check_options(
    b: &mut Binder,
    rel: &Relation,
    cmd: RlsCmd,
    kind: WcoKind,
    force_using: bool,
    out: &mut Vec<TargetWco>,
) -> Result<()> {
    let (perm, restr) = policies_for(b, rel, cmd)?;
    let pick = |p: &Policy| -> Option<StoredExpr> {
        if !force_using {
            if let Some(w) = &p.with_check {
                return Some(w.clone());
            }
        }
        p.using.clone()
    };
    let mut permissive: Vec<BoundExpr> = Vec::new();
    for p in &perm {
        if let Some(stored) = pick(p) {
            permissive.push(bind_policy_expr(b, rel, &stored)?);
        }
    }
    if permissive.is_empty() {
        out.push(TargetWco { kind, relname: rel.name.clone(), polname: None, expr: BoundExpr::bool_const(false) });
        return Ok(());
    }
    out.push(TargetWco { kind, relname: rel.name.clone(), polname: None, expr: or_all(permissive) });
    for p in &restr {
        if let Some(stored) = pick(p) {
            let expr = bind_policy_expr(b, rel, &stored)?;
            out.push(TargetWco { kind, relname: rel.name.clone(), polname: Some(p.name.clone()), expr });
        }
    }
    Ok(())
}

/// The WHERE clause of the wrapper [`wrap_select`] builds: an AND with one argument for each security level.
fn by_level(quals: Vec<BoundExpr>) -> Option<BoundExpr> {
    let and = BoolExpr { op: BoolOp::And, args: quals };
    (!and.args.is_empty()).then(|| BoundExpr::new(ExprKind::Bool(Box::new(and)), TypeId::BOOL))
}

/// The conditions of a [`wrap_select`] wrapper, one for each security level.
pub fn security_levels(where_: BoundExpr) -> Vec<BoundExpr> {
    match where_.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => b.args,
        kind => vec![BoundExpr { kind, ..where_ }],
    }
}

/// Security quals for a DML target (UPDATE/DELETE; module docs): the command's USING quals, then the
/// SELECT ones when `reads` (the statement references the table's columns). Over rt 1.
pub fn target_quals(b: &mut Binder, rel: &Relation, cmd: RlsCmd, reads: bool) -> Result<Vec<BoundExpr>> {
    let mut out = Vec::new();
    if !rls_active(b, rel)? {
        return Ok(out);
    }
    security_quals(b, rel, cmd, &mut out)?;
    if reads {
        security_quals(b, rel, RlsCmd::Select, &mut out)?;
    }
    Ok(out)
}

/// A row lock also needs the UPDATE policies (PG `get_row_security_policies` for a SELECT that requires
/// ACL_UPDATE). `entry` is a locked range-table entry; the lock reaches into sub-selects and views, where
/// each table with row security sits in the wrapper built by [`wrap_select`]. Call it before the entry is
/// marked: an entry that is marked already, by a clause further in, has its conditions.
pub fn add_locking_quals(b: &mut Binder, entry: &mut RangeEntry) -> Result<()> {
    if entry.access.lock {
        return Ok(());
    }
    let RangeKind::Subquery { query } = &mut entry.kind else { return Ok(()) };
    let QueryBody::Select(sel) = &mut query.body else { return Ok(()) };
    if !entry.access.rls_wrapper {
        return sel.range_table.iter_mut().try_for_each(|inner| add_locking_quals(b, inner));
    }
    let Some(inner) = sel.range_table.first() else { return Ok(()) };
    let RangeKind::Relation { oid, .. } = &inner.kind else { return Ok(()) };
    let env = b.env;
    let Some(rel) = env.snapshot().relation(*oid) else { return Ok(()) };
    // Below a view the policies are those of the view's owner.
    let all = b.with_check_as(inner.access.check_as, |b| {
        let mut all = Vec::new();
        security_quals(b, rel, RlsCmd::Update, &mut all)?;
        security_quals(b, rel, RlsCmd::Select, &mut all)?;
        Ok(all)
    })?;
    // PostgreSQL adds a condition that is already there only once (`list_append_unique`), so a volatile
    // one that both commands share runs once per row. It compares whole conditions, never their parts.
    let mut quals: Vec<BoundExpr> = Vec::with_capacity(all.len());
    for qual in all {
        if !quals.contains(&qual) {
            quals.push(qual);
        }
    }
    sel.has_sublinks |= quals.iter().any(BoundExpr::contains_sublink);
    sel.where_ = by_level(quals);
    Ok(())
}

/// WITH CHECK options for an INSERT/UPDATE target (module docs). Over rt 1.
pub fn target_wcos(b: &mut Binder, rel: &Relation, cmd: RlsCmd, reads: bool) -> Result<Vec<TargetWco>> {
    let mut out = Vec::new();
    if !rls_active(b, rel)? {
        return Ok(out);
    }
    let kind = if cmd == RlsCmd::Insert { WcoKind::RlsInsert } else { WcoKind::RlsUpdate };
    with_check_options(b, rel, cmd, kind, false, &mut out)?;
    if reads {
        with_check_options(b, rel, RlsCmd::Select, kind, true, &mut out)?;
    }
    Ok(out)
}

/// Checks of the EXISTING row for the DML actions that cannot filter it away in the scan (MERGE
/// UPDATE/DELETE, ON CONFLICT DO UPDATE): the command's USING quals, plus the SELECT ones when
/// `reads`, raised as errors (PG `add_with_check_options(..., force_using)`). Over rt 1.
pub fn existing_row_checks(b: &mut Binder, rel: &Relation, cmd: RlsCmd, kind: WcoKind, reads: bool) -> Result<Vec<TargetWco>> {
    let mut out = Vec::new();
    if !rls_active(b, rel)? {
        return Ok(out);
    }
    with_check_options(b, rel, cmd, kind, true, &mut out)?;
    if reads {
        with_check_options(b, rel, RlsCmd::Select, kind, true, &mut out)?;
    }
    Ok(out)
}

/// A table read in FROM under RLS (module docs): the relation entry becomes a sub-query with the same
/// columns (attnum `k` <-> output `k`, dropped slots included) filtered by the SELECT policies.
pub fn wrap_select(b: &mut Binder, rel: &Relation, entry: RangeEntry) -> Result<RangeEntry> {
    if !matches!(entry.kind, RangeKind::Relation { .. }) || !rls_active(b, rel)? {
        return Ok(entry);
    }
    let mut quals = Vec::new();
    security_quals(b, rel, RlsCmd::Select, &mut quals)?;
    let mut inner = entry.clone();
    inner.alias = rel.name.clone();
    inner.visible = true;
    inner.lateral = false;
    // The columns the statement references are recorded on the wrapper as they are bound; the
    // planner hands them to this scan. Columns only the policies read need no privilege.
    inner.access.select_cols = Vec::new();
    let mut target_list: Vec<TargetEntry> = Vec::with_capacity(rel.columns.len());
    let mut output: Vec<OutputColumn> = Vec::with_capacity(rel.columns.len());
    for (i, c) in rel.columns.iter().enumerate() {
        let attnum = (i + 1) as i16;
        let ty = if c.dropped { TypeId::of(0) } else { c.type_id };
        let name = entry.columns.get(i).map(|rc| rc.name.clone()).unwrap_or_else(|| c.name.clone());
        let origin = if c.dropped { None } else { Some(ColumnOrigin { table: rel.oid, attnum }) };
        target_list.push(TargetEntry { expr: BoundExpr::column(0, 1, attnum, ty), name: name.clone(), junk: false, origin });
        output.push(OutputColumn { name, ty, origin });
    }
    let where_ = by_level(quals);
    let has_sublinks = where_.as_ref().is_some_and(|w| w.contains_sublink());
    let sel = BoundSelect {
        range_table: vec![inner],
        from: vec![FromItem::Range(1)],
        where_,
        target_list,
        group_by: GroupBy::default(),
        having: None,
        distinct: DistinctSpec::None,
        windows: Vec::new(),
        has_aggs: false,
        has_windows: false,
        has_target_srfs: false,
        has_sublinks,
    };
    let query = BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        locking: Vec::new(),
    };
    Ok(RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(query) },
        alias: entry.alias,
        columns: entry.columns,
        lateral: entry.lateral,
        visible: entry.visible,
        access: AccessNeeded { rls_wrapper: true, ..AccessNeeded::default() },
    })
}
