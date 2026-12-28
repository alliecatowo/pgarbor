//! CREATE TABLE hierarchy clauses (amendment pgarbor-sql-06): `INHERITS (...)`, `PARTITION BY
//! strategy (...)`, `PARTITION OF parent {FOR VALUES ... | DEFAULT}` and `ON COMMIT`. PG references:
//! `parse_utilcmd.c` (`transformPartitionBound`, `transformPartitionBoundValue`,
//! `transformPartitionRangeBounds`, `validateInfiniteBounds`), `tablecmds.c`
//! (`transformPartitionSpec`, `DefineRelation`).
//!
//! The binder resolves parents and validates the bound against the parent's key; column merging,
//! overlap checks and constraint inheritance are the catalog's job (`ddl::inherit`,
//! `ddl::partitioned`). Child expressions are bound over `local columns ++ inherited-only columns`
//! (partitions: the parent's visible columns), see `pgarbor_catalog::ddl::inherit`.
use pgarbor_catalog::model::index::IndexMethod;
use pgarbor_catalog::ddl::common::is_system_column_name;
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, OnCommitAction, PartitionKeyItemSpec, PartitionKeySpec, PartitionOfSpec,
};
use pgarbor_catalog::model::{RelKind, Relation};
use pgarbor_catalog::CatalogEnv;
use pgarbor_catalog::model::Persistence;
use pgarbor_catalog::partition::{self, BoundPositions, PartitionBound, RangeValue};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::context::IoConfig;
use pgarbor_types::{io, Datum, IoCtx, TypeEnv, TypeId};
use sqlparser::ast::{
    CreateTable, Expr, ForValues, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectName, ObjectNamePart, OnCommit,
    PartitionBoundValue,
};

use super::inline_volatility::{inlined_volatility, inlines_to_const};
use super::coerce::coerce_assignment;
use super::context::{Binder, BoundArg, ExprCtx};
use super::ddl_index::{resolve_table_opclass, IndexAm};
use super::stored;
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, ExprKind};
use crate::names::QualName;
use crate::table_layout::TableLayout;

/// PG `MaxAllocSize` (`memutils.h`): largest single `palloc` request (1 GiB - 1).
const MAX_ALLOC_SIZE: u64 = 0x3fff_ffff;

/// Match PG `create_hash_bounds` (`partbounds.c`): `palloc(greatest_modulus * sizeof(int))`
/// when `RelationGetPartitionDesc(parent, true)` builds bounds for existing hash partitions.
/// Because every hash partition modulus must divide the next larger one, `greatest_modulus`
/// equals the maximum modulus across non-detached hash partitions.
fn check_existing_hash_bounds(env: &CatalogEnv, parent: &Relation) -> Result<()> {
    let snap = env.snapshot();
    let mut greatest = 0u64;
    for (oid, bound) in partition::all_partitions_of(snap, parent.oid)? {
        if snap.relation(oid).is_some_and(|r| r.detach_pending) {
            continue;
        }
        if let PartitionBound::Hash { modulus, .. } = bound {
            greatest = greatest.max(u64::from(modulus));
        }
    }
    let size = greatest.saturating_mul(4);
    if size > MAX_ALLOC_SIZE {
        return Err(PgError::internal(format!("invalid memory alloc request size {size}")));
    }
    Ok(())
}

/// Like `ddl_alter::fold_bound_value`, also folding constant `ROW(...)` / composite expressions
/// (including nested rows, casts, collations, and unconstrained domains).
fn fold_bound_expr(b: &Binder, e: &BoundExpr) -> Result<Option<Datum>> {
    match &e.kind {
        ExprKind::Row(row) => {
            let mut fields = Vec::with_capacity(row.args.len());
            for arg in &row.args {
                match fold_bound_expr(b, arg)? {
                    Some(v) => fields.push(v),
                    None => return Ok(None),
                }
            }
            Ok(Some(Datum::Record(pgarbor_types::record_version::planned(b.env, e.ty, row.version, fields))))
        }
        ExprKind::Collate(c) => fold_bound_expr(b, &c.arg),
        ExprKind::CoerceToDomain(c) if !domain_is_constrained(b.env, c.domain) => fold_bound_expr(b, &c.arg),
        ExprKind::Cast(c) if c.plan.user_functions().is_empty() => {
            let Some(v) = fold_bound_expr(b, &c.arg)? else { return Ok(None) };
            let ts = pgarbor_types::context::TestSession {
                now: b.ctx.statement_timestamp,
                ..pgarbor_types::context::TestSession::default()
            };
            let ctx = pgarbor_types::context::FuncCtx {
                env: b.env,
                io: &b.ctx.io_config,
                session: &ts,
                arg_types: &[],
                result_type: e.ty,
                collation: 0,
            };
            Ok(Some(pgarbor_types::cast::apply_cast(&c.plan, v, &ctx)?))
        }
        _ => super::ddl_alter::fold_bound_value(b, e),
    }
}

/// Parents of the table being created.
pub(super) struct Hierarchy<'r> {
    /// `INHERITS` parents in written order.
    pub inherits: Vec<&'r Relation>,
    /// `PARTITION OF` parent.
    pub partition_parent: Option<&'r Relation>,
}

impl<'r> Hierarchy<'r> {
    pub fn parent_oids(&self) -> Vec<Oid> {
        self.inherits.iter().map(|r| r.oid).collect()
    }

    pub fn has_parents(&self) -> bool {
        !self.inherits.is_empty() || self.partition_parent.is_some()
    }

    /// Collation of the new table's column `name`: its own declaration, else the parent's.
    fn column_collation(&self, local: &[ColumnSpec], name: &str) -> Option<Oid> {
        let parents = self.partition_parent.into_iter().chain(self.inherits.iter().copied());
        local
            .iter()
            .find(|c| c.name == name)
            .and_then(|c| c.collation)
            .or_else(|| parents.filter_map(|p| p.column_by_name(name)).map(|c| c.collation).next())
    }

    /// Column scope for binding the child's expressions (module docs).
    pub fn scope(&self, local: &[ColumnSpec]) -> Vec<(String, TypeId)> {
        if let Some(p) = self.partition_parent {
            return p.visible_columns().map(|c| (c.name.clone(), c.type_id)).collect();
        }
        let mut out: Vec<(String, TypeId)> = local.iter().map(|c| (c.name.clone(), c.type_id)).collect();
        let mut inherited: Vec<(String, TypeId)> = Vec::new();
        for p in &self.inherits {
            for c in p.visible_columns() {
                if !inherited.iter().any(|(n, _)| n == &c.name) {
                    inherited.push((c.name.clone(), c.type_id));
                }
            }
        }
        for (n, t) in inherited {
            if !out.iter().any(|(o, _)| o == &n) {
                out.push((n, t));
            }
        }
        out
    }
}

fn at(e: PgError, pos: Option<u32>) -> PgError {
    diag::with_position(e, pos)
}

fn open_parent<'r>(env: &'r CatalogEnv, qn: &QualName) -> Result<&'r Relation> {
    if env.lookup_class(qn.schema_str(), &qn.name)?.is_none() {
        return Err(env.missing_relation(qn.schema_str(), &qn.name));
    }
    env.resolve_relation(qn.schema_str(), &qn.name)
}

/// Resolve `INHERITS` parents and the `PARTITION OF` parent.
pub(super) fn bind_hierarchy<'r>(b: &mut Binder<'r>, ct: &CreateTable) -> Result<Hierarchy<'r>> {
    let env = b.env;
    // parse_utilcmd.c runs this check before any parent is looked up.
    if ct.partition_by.is_some() && ct.partition_of.is_none() && ct.inherits.as_ref().is_some_and(|n| !n.is_empty()) {
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "cannot create partitioned table as inheritance child"));
    }
    let mut inherits = Vec::new();
    if let Some(names) = &ct.inherits {
        for name in names {
            let qn = b.qual(name)?;
            inherits.push(open_parent(env, &qn)?);
        }
    }
    let partition_parent = match &ct.partition_of {
        Some(name) => {
            let qn = b.qual(name)?;
            let rel = open_parent(env, &qn)?;
            if rel.kind != RelKind::PartitionedTable {
                return Err(if matches!(rel.kind, RelKind::Table | RelKind::ForeignTable) {
                    PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("\"{}\" is not partitioned", rel.name))
                } else {
                    PgError::new(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("inherited relation \"{}\" is not a table or foreign table", rel.name),
                    )
                });
            }
            Some(rel)
        }
        None => None,
    };
    Ok(Hierarchy { inherits, partition_parent })
}

/// Type of a `PARTITION OF` column entry (no type written): the parent's column type; 42703 when
/// the parent has no such column.
pub(super) fn partition_column_type(parent: &Relation, name: &str) -> Result<TypeId> {
    parent
        .column_by_name(name)
        .map(|c| c.type_id)
        .ok_or_else(|| PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{name}\" does not exist")))
}

/// `ON COMMIT` (42P16 on a permanent table).
pub(super) fn bind_on_commit(ct: &CreateTable, temporary: bool) -> Result<OnCommitAction> {
    let action = match ct.on_commit {
        None => return Ok(OnCommitAction::Noop),
        Some(OnCommit::DeleteRows) => OnCommitAction::DeleteRows,
        Some(OnCommit::PreserveRows) => OnCommitAction::PreserveRows,
        Some(OnCommit::Drop) => OnCommitAction::Drop,
    };
    if !temporary {
        return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, "ON COMMIT can only be used on temporary tables"));
    }
    Ok(action)
}

/// Expression context of partition key expressions (PG `EXPR_KIND_PARTITION_EXPRESSION`).
fn partition_expr_ctx() -> ExprCtx {
    ExprCtx {
        clause: ExprClause::Other("partition key expressions"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: false,
        columns_ok: true,
    }
}

/// Expression context of partition bound values (PG `EXPR_KIND_PARTITION_BOUND`).
fn partition_bound_ctx() -> ExprCtx {
    ExprCtx {
        clause: ExprClause::Other("partition bound"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: false,
        columns_ok: false,
    }
}

/// `PARTITION BY RANGE|LIST|HASH (item, ...)`, bound inside the table expression scope (`scope`
/// gives column names by binder position, `columns` the table's own columns). Errors about a key column
/// point at its item; errors inside a key expression have no position (`ComputePartitionAttrs`).
pub(super) fn bind_partition_by(
    b: &mut Binder,
    expr: &Expr,
    scope: &[(String, TypeId)],
    columns: &[ColumnSpec],
    hierarchy: &Hierarchy,
    layout: &TableLayout,
) -> Result<PartitionKeySpec> {
    let Expr::Function(f) = expr else {
        return Err(diag::syntax_error_near(&expr.to_string(), None));
    };
    let strategy_name = f.name.to_string().to_ascii_lowercase();
    let strategy = match strategy_name.as_str() {
        "range" => b'r',
        "list" => b'l',
        "hash" => b'h',
        other => {
            return Err(at(
                PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("unrecognized partitioning strategy \"{other}\""),
                ),
                layout.strategy_pos,
            ))
        }
    };
    let args: Vec<&Expr> = match &f.args {
        FunctionArguments::List(list) => {
            let mut v = Vec::with_capacity(list.args.len());
            for a in &list.args {
                match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => v.push(e),
                    _ => return Err(diag::syntax_error_near(&a.to_string(), None)),
                }
            }
            v
        }
        _ => return Err(diag::syntax_error_near(&f.to_string(), None)),
    };
    if strategy == b'l' && args.len() != 1 {
        return Err(PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            "cannot use \"list\" partition strategy with more than one column",
        ));
    }
    let method = if strategy == b'h' { IndexMethod::Hash } else { IndexMethod::Btree };
    let invalid = |msg: String| PgError::new(SqlState::INVALID_OBJECT_DEFINITION, msg);
    let mut items = Vec::with_capacity(args.len());
    for (i, a) in args.into_iter().enumerate() {
        let written = layout.partition_items.get(i);
        let pos = written.map(|w| w.pos);
        // A plain column name, possibly parenthesized or with a COLLATE clause, is a column key. The
        // outermost COLLATE decides, inside the parentheses or after them.
        let mut inner = a;
        let mut collate: Option<&ObjectName> = None;
        let mut parenthesized = false;
        loop {
            match inner {
                Expr::Nested(e) => {
                    parenthesized = true;
                    inner = e;
                }
                Expr::Collate { expr, collation } => {
                    collate = collate.or(Some(collation));
                    inner = expr;
                }
                _ => break,
            }
        }
        // A parenthesized name that is no column is an expression: the table's whole row, say.
        let mut refs: Vec<i16> = Vec::new();
        let column_name = match inner {
            Expr::Identifier(id) => {
                let name = b.ident(id);
                (!parenthesized || scope.iter().any(|(n, _)| n == &name) || is_system_column_name(&name)).then_some(name)
            }
            _ => None,
        };
        let mut item = if let Some(name) = column_name {
            if is_system_column_name(&name) {
                if parenthesized {
                    return Err(invalid("partition key expressions cannot contain system column references".into()));
                }
                return Err(at(invalid(format!("cannot use system column \"{name}\" in partition key")), pos));
            }
            if !scope.iter().any(|(n, _)| n == &name) {
                return Err(at(
                    PgError::new(
                        SqlState::UNDEFINED_COLUMN,
                        format!("column \"{name}\" named in partition key does not exist"),
                    ),
                    pos,
                ));
            }
            if columns.iter().any(|c| c.name == name && c.generated.is_some()) {
                return Err(at(
                    invalid("cannot use generated column in partition key".into())
                        .with_detail(format!("Column \"{name}\" is a generated column.")),
                    pos,
                ));
            }
            PartitionKeyItemSpec::column(name)
        } else {
            let collation_of = |attnum: i16| {
                let name = scope_name(scope, attnum)?;
                hierarchy.column_collation(columns, name)
            };
            // A COLLATE inside the parentheses belongs to the expression, whose collation it decides;
            // one after them belongs to the key item, and the expression must derive its own.
            let key = match a {
                Expr::Collate { expr, .. } => expr,
                _ => a,
            };
            bind_partition_expr(b, key, i + 1, scope, &collation_of, &mut refs).map_err(|mut e| {
                e.position = None;
                e
            })?
        };
        // A whole-row reference (attribute 0) reads every column.
        let generated = columns.iter().find(|c| {
            c.generated.is_some()
                && (refs.contains(&0)
                    || refs.iter().any(|a| scope_name(scope, *a) == Some(c.name.as_str())))
        });
        if let Some(c) = generated {
            return Err(at(
                invalid("cannot use generated column in partition key".into())
                    .with_detail(format!("Column \"{}\" is a generated column.", c.name)),
                pos,
            ));
        }
        let key_type = item.expr_type.or_else(|| {
            item.column.as_ref().and_then(|c| scope.iter().find(|(n, _)| n == c)).map(|(_, t)| *t)
        });
        if let Some(name) = collate {
            item.collation = Some(bind_key_collation(b, name, key_type)?);
        }
        if let Some(name) = written.and_then(|w| w.opclass.as_ref()) {
            let ty = key_type.map_or(0, |t| t.oid);
            let unsupported = || PgError::unimplemented("SQL-30", "a partition key with this operator class");
            let opclass = resolve_table_opclass(b, name, ty, IndexAm::builtin(method)).map_err(|e| {
                if e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED { at(unsupported(), pos) } else { e }
            })?;
            // A hash class without the function it needs is refused when a partition or a row first asks for it.
            if method == IndexMethod::Btree && !partition::supports_opclass(b.env, ty, opclass, method) {
                return Err(at(unsupported(), pos));
            }
            item.opclass = Some(opclass);
        } else if let Some(ty) = key_type {
            // The default class may be a user class with an order (or hash) of its own.
            let default = pgarbor_catalog::index_am::default_opclass(b.env, ty.oid, method);
            if method == IndexMethod::Btree && default.is_some_and(|class| !partition::supports_opclass(b.env, ty.oid, class, method)) {
                return Err(at(PgError::unimplemented("SQL-30", "a partition key with this operator class"), pos));
            }
        }
        items.push(item);
    }
    Ok(PartitionKeySpec { strategy, items })
}

/// The `COLLATE` of a key item of type `ty`. PG looks it up without a parse state: no error position.
fn bind_key_collation(b: &mut Binder, name: &ObjectName, ty: Option<TypeId>) -> Result<Oid> {
    let qn: QualName = b.qual(name)?;
    let oid = b.env.collation_oid(qn.schema_str(), &qn.name)?;
    if let Some(ty) = ty {
        if TypeEnv::type_info(b.env, ty.oid).is_none_or(|t| t.collation == 0) {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("collations are not supported by type {}", b.type_name(ty)),
            ));
        }
    }
    Ok(oid)
}

fn scope_name(scope: &[(String, TypeId)], attnum: i16) -> Option<&str> {
    usize::try_from(attnum).ok()?.checked_sub(1).and_then(|i| scope.get(i)).map(|(n, _)| n.as_str())
}

/// Partition key item `number` (from 1), an expression over the columns `scope` whose collations
/// `collation_of` gives by attribute number.
fn bind_partition_expr(
    b: &mut Binder,
    e: &Expr,
    number: usize,
    scope: &[(String, TypeId)],
    collation_of: &dyn Fn(i16) -> Option<Oid>,
    refs: &mut Vec<i16>,
) -> Result<PartitionKeyItemSpec> {
    let invalid = |msg: &str| PgError::new(SqlState::INVALID_OBJECT_DEFINITION, msg);
    let names = |attnum: i16| scope_name(scope, attnum).map(str::to_string);
    // Checked before the expression is stored: stored text only names user columns.
    let bound = super::expr::bind_expr(b, e, partition_expr_ctx())?;
    if bound.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum < 0)) {
        return Err(invalid("partition key expressions cannot contain system column references"));
    }
    let mut columns = Vec::new();
    bound.collect_columns(0, &mut columns);
    refs.extend(columns.iter().map(|c| c.attnum));
    let table = Some(pgarbor_catalog::ddl::spec::SELF_REL);
    // A collated column is a column key carrying that collation (PG strips top-level CollateExprs).
    let (mut inner, mut collation) = (&bound, None);
    while let ExprKind::Collate(c) = &inner.kind {
        collation = collation.or(Some(c.collation));
        inner = &c.arg;
    }
    let stored_expr = stored::store_expr(b, inner, table, &names)?;
    if let ExprKind::Column(c) = &inner.kind {
        if let Some(name) = names(c.attnum) {
            return Ok(PartitionKeyItemSpec { collation, ..PartitionKeyItemSpec::column(name) });
        }
    }
    // PG `CheckAttributeType` with CHKATYPE_IS_PARTKEY: a pseudo-type key (record, unknown) is refused first.
    // A whole-row reference has its table's composite type in PG, not record, so it is not refused here.
    let whole_row = bound.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0));
    if !whole_row && pgarbor_types::TypeEnv::type_info(b.env, bound.ty.oid).is_some_and(|t| t.typtype == b'p') {
        return Err(PgError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            format!("partition key column {number} has pseudo-type {}", b.type_name(bound.ty)),
        ));
    }
    let collation = super::order::table_expr_collation(b, &bound, collation_of)?;
    if inlined_volatility(b, &bound)? != Volatility::Immutable {
        return Err(invalid("functions in partition key expression must be marked IMMUTABLE"));
    }
    if inlines_to_const(b, inner)? {
        return Err(invalid("cannot use constant expression as partition key"));
    }
    if collation.is_none() {
        return Err(PgError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            format!(
                "no collation was derived for partition key column {number} with collatable type {}",
                b.type_name(bound.ty)
            ),
        )
        .with_hint("Use the COLLATE clause to set the collation explicitly."));
    }
    // That of the stored expression: none where only the stripped COLLATE settled it.
    let expr_collation = super::order::table_expr_collation(b, inner, collation_of)?.unwrap_or(0);
    Ok(PartitionKeyItemSpec {
        column: None,
        expr: Some(stored_expr),
        expr_type: Some(bound.ty),
        expr_collation,
        collation: None,
        opclass: None,
        self_row: matches!(&inner.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0),
    })
}

/// Text of a datum in the bound's canonical (ISO, DateStyle-independent) form.
fn datum_text(env: &dyn TypeEnv, ty: TypeId, d: &Datum) -> Result<String> {
    let cfg = IoConfig::default();
    io::output(&IoCtx::new(env, &cfg), ty, d)
}

/// Whether `domain` or a domain it is based on has a CHECK or NOT NULL constraint.
fn domain_is_constrained(env: &pgarbor_catalog::CatalogEnv, mut domain: pgarbor_common::Oid) -> bool {
    loop {
        if !env.snapshot().domain_constraints(domain).is_empty() {
            return true;
        }
        match TypeEnv::type_info(env, domain) {
            Some(info) if info.typtype == b'd' && info.basetype != domain => domain = info.basetype,
            _ => return false,
        }
    }
}

/// One bound value coerced to the key item type (PG `transformPartitionBoundValue`). `None` = NULL.
fn bound_value(b: &mut Binder, e: &Expr, col_name: &str, ty: TypeId) -> Result<Option<String>> {
    let pos = b.pos(e);
    let bound = super::expr::bind_expr(b, e, partition_bound_ctx())?;
    let coerced = match coerce_assignment(b, &BoundArg::new(bound.clone(), pos), col_name, ty) {
        Ok(c) => c,
        Err(err) if err.sqlstate == SqlState::DATATYPE_MISMATCH || err.sqlstate == SqlState::CANNOT_COERCE => {
            let tn = b.type_name_typmod(ty);
            return Err(at(
                PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("specified value cannot be cast to type {tn} for column \"{col_name}\""),
                ),
                pos,
            ));
        }
        Err(err) => return Err(err),
    };
    let env = b.env;
    if let ExprKind::Const(d) = &coerced.kind {
        if d.is_null() {
            return Ok(None);
        }
        return Ok(Some(datum_text(env, ty, d)?));
    }
    // A cast over a constant: re-read the constant's text with the key type's input function.
    let mut inner = &coerced;
    loop {
        match &inner.kind {
            ExprKind::Const(d) => {
                if d.is_null() {
                    return Ok(None);
                }
                let text = datum_text(env, inner.ty, d)?;
                let cfg = IoConfig::default();
                let v = io::input(&IoCtx::new(env, &cfg), ty, &text)?;
                return Ok(Some(datum_text(env, ty, &v)?));
            }
            ExprKind::FuncCall(f) if f.args.len() == 1 => inner = &f.args[0],
            ExprKind::Cast(c) => inner = &c.arg,
            // A written `COLLATE` does not change the value, which PG folds here.
            ExprKind::Collate(c) => inner = &c.arg,
            // A domain without constraints only relabels; checking one here is not supported yet.
            ExprKind::CoerceToDomain(c) if !domain_is_constrained(env, c.domain) => inner = &c.arg,
            _ => break,
        }
    }
    // Built from constants, built-in functions (`2 + 1`, `current_timestamp`), or `ROW(...)`: PG evaluates it now.
    match fold_bound_expr(b, &coerced)? {
        Some(d) if d.is_null() => Ok(None),
        Some(d) => Ok(Some(datum_text(env, ty, &d)?)),
        None => Err(at(PgError::unimplemented("SQL-30", "non-constant partition bound expressions"), pos)),
    }
}

/// A partition is temporary exactly when its parent is (PG `MergeAttributes`).
pub(super) fn check_partition_persistence(parent: &Relation, persistence: Persistence) -> Result<()> {
    let temporary = persistence == Persistence::Temp;
    if (parent.persistence == Persistence::Temp) == temporary {
        return Ok(());
    }
    let (child, of) = if temporary { ("temporary", "permanent") } else { ("permanent", "temporary") };
    Err(PgError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("cannot create a {child} relation as partition of {of} relation \"{}\"", parent.name),
    ))
}

/// `FOR VALUES ...` / `DEFAULT` against the parent's partition key (PG `transformPartitionBound`).
pub(super) fn bind_partition_bound(b: &mut Binder, parent: &Relation, fv: &ForValues, after: Option<usize>) -> Result<PartitionOfSpec> {
    let mut positions = match after {
        Some(byte) => bound_positions(b.src, byte),
        None => BoundPositions::default(),
    };
    let Some(key) = &parent.partition_key else {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not partitioned", parent.name)));
    };
    let types = partition::key_types(parent);
    let names = partition::key_names(b.env, parent);
    let strategy = key.strategy;
    // PG `DefineRelation` (`tablecmds.c`) calls `RelationGetPartitionDesc(parent, true)` before
    // `transformPartitionBound`, which builds bounds over existing hash partitions.
    if strategy == b'h' {
        check_existing_hash_bounds(b.env, parent)?;
        partition::hash_procs(b.env, parent)?;
    }
    let bound = match fv {
        ForValues::Default => {
            if strategy == b'h' {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "a hash-partitioned table may not have a default partition",
                ));
            }
            PartitionBound::Default
        }
        ForValues::With { modulus, remainder } => {
            if strategy != b'h' {
                return Err(diag::with_position(wrong_strategy(strategy), positions.spec));
            }
            if *modulus == 0 || *modulus > i32::MAX as u64 {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "modulus for hash partition must be an integer value greater than zero",
                ));
            }
            if remainder >= modulus {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "remainder for hash partition must be less than modulus",
                ));
            }
            PartitionBound::Hash { modulus: *modulus as u32, remainder: *remainder as u32 }
        }
        ForValues::In(values) => {
            if strategy != b'l' {
                return Err(diag::with_position(wrong_strategy(strategy), positions.spec));
            }
            let ty = types.first().copied().unwrap_or(TypeId::TEXT);
            let name = names.first().cloned().unwrap_or_default();
            let mut out: Vec<Option<String>> = Vec::new();
            let mut list_pos: Vec<Option<u32>> = Vec::new();
            for (i, v) in values.iter().enumerate() {
                let val = bound_value(b, v, &name, ty)?;
                if !out.contains(&val) {
                    out.push(val);
                    list_pos.push(positions.list.get(i).copied().flatten());
                }
            }
            positions.list = list_pos;
            PartitionBound::List(out)
        }
        ForValues::From { from, to } => {
            if strategy != b'r' {
                return Err(diag::with_position(wrong_strategy(strategy), positions.spec));
            }
            if from.len() != types.len() {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "FROM must specify exactly one value per partitioning column",
                ));
            }
            if to.len() != types.len() {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "TO must specify exactly one value per partitioning column",
                ));
            }
            let lower = range_values(b, from, &types, &names, &positions.lower)?;
            let upper = range_values(b, to, &types, &names, &positions.upper)?;
            PartitionBound::Range { lower, upper }
        }
    };
    Ok(PartitionOfSpec { parent: parent.oid, bound, positions })
}

fn wrong_strategy(strategy: u8) -> PgError {
    PgError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!("invalid bound specification for a {} partition", partition::strategy_name(strategy)),
    )
}

/// `positions` are the error cursors of the bound's items (PG `parser_errposition` on the datum).
fn range_values(
    b: &mut Binder,
    vals: &[PartitionBoundValue],
    types: &[TypeId],
    names: &[String],
    positions: &[Option<u32>],
) -> Result<Vec<RangeValue>> {
    let mut out = Vec::with_capacity(vals.len());
    for (i, v) in vals.iter().enumerate() {
        out.push(match v {
            PartitionBoundValue::MinValue => RangeValue::MinValue,
            PartitionBoundValue::MaxValue => RangeValue::MaxValue,
            PartitionBoundValue::Expr(e) => {
                let ty = types.get(i).copied().unwrap_or(TypeId::TEXT);
                let name = names.get(i).cloned().unwrap_or_default();
                match bound_value(b, e, &name, ty)? {
                    Some(s) => RangeValue::Value(s),
                    None => {
                        return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, "cannot specify NULL in range bound"))
                    }
                }
            }
        });
    }
    // validateInfiniteBounds
    let mut kind = 0u8;
    for (i, v) in out.iter().enumerate() {
        let at = positions.get(i).copied().flatten();
        let k = match v {
            RangeValue::Value(_) => 0,
            RangeValue::MinValue => 1,
            RangeValue::MaxValue => 2,
        };
        if k == kind {
            continue;
        }
        match kind {
            0 => kind = k,
            2 => {
                let err = PgError::new(SqlState::DATATYPE_MISMATCH, "every bound following MAXVALUE must also be MAXVALUE");
                return Err(diag::with_position(err, at));
            }
            _ => {
                let err = PgError::new(SqlState::DATATYPE_MISMATCH, "every bound following MINVALUE must also be MINVALUE");
                return Err(diag::with_position(err, at));
            }
        }
    }
    Ok(out)
}

/// Byte offset just after the `PARTITION OF` parent name (start of the bound scan).
pub(super) fn after_parent_name(b: &Binder, name: &ObjectName) -> Option<usize> {
    match name.0.last() {
        Some(ObjectNamePart::Identifier(id)) => b.src.byte_offset(id.span.end),
        _ => None,
    }
}

/// Error cursor positions of the bound written after byte `start` (`FOR VALUES ...` / `DEFAULT`):
/// a light scan of the source text (quotes, parentheses, commas, words).
fn bound_positions(src: &crate::source::SourceMap, start: usize) -> BoundPositions {
    let text = src.text();
    let bytes = text.as_bytes();
    // (upper-cased word or punctuation, byte offset, paren depth)
    let mut toks: Vec<(String, usize, i32)> = Vec::new();
    let mut i = start.min(bytes.len());
    let mut depth = 0i32;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if c == b'\'' {
            let st = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            toks.push(("'".to_string(), st, depth));
        } else if c == b'(' {
            toks.push(("(".to_string(), i, depth));
            depth += 1;
            i += 1;
        } else if c == b')' {
            depth -= 1;
            toks.push((")".to_string(), i, depth));
            i += 1;
        } else if c == b',' || c == b';' {
            toks.push((String::from(c as char), i, depth));
            i += 1;
            if c == b';' {
                break;
            }
        } else {
            let st = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'(' | b')' | b',' | b'\'' | b';') {
                i += 1;
            }
            toks.push((text[st..i].to_ascii_uppercase(), st, depth));
        }
        if toks.len() > 4096 {
            break;
        }
    }
    let pos = |byte: usize| Some(src.pos_of_byte(byte));
    let mut out = BoundPositions::default();
    let Some(k) = toks.iter().position(|t| t.0 == "FOR" || t.0 == "DEFAULT") else { return out };
    // PartitionBoundSpec.location: the word after `FOR VALUES`, or `DEFAULT`.
    let spec = if toks[k].0 == "FOR" { toks.get(k + 2).unwrap_or(&toks[k]) } else { &toks[k] };
    out.spec = pos(spec.1);
    if toks[k].0 == "FOR" && toks.get(k + 1).is_some_and(|t| t.0 == "VALUES") {
        out.bound_keyword = toks.get(k + 2).and_then(|t| pos(t.1));
    }
    // Items of the parenthesized list starting at token index `open`.
    let items = |open: usize| -> Vec<Option<u32>> {
        let mut v = Vec::new();
        let mut expect = true;
        for t in toks.iter().skip(open + 1) {
            if t.2 == 0 && t.0 == ")" {
                break;
            }
            if t.2 == 1 && t.0 == "," {
                expect = true;
                continue;
            }
            if expect {
                v.push(pos(t.1));
                expect = false;
            }
        }
        v
    };
    for (j, t) in toks.iter().enumerate().skip(k) {
        let open = toks.get(j + 1).filter(|n| n.0 == "(").map(|_| j + 1);
        match (t.0.as_str(), open) {
            ("IN", Some(o)) if out.list.is_empty() => out.list = items(o),
            ("FROM", Some(o)) if out.lower.is_empty() => out.lower = items(o),
            ("TO", Some(o)) if out.upper.is_empty() => out.upper = items(o),
            _ => {}
        }
    }
    out
}
