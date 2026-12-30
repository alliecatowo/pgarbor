use pgarbor_catalog::ddl::common::is_system_column_name;
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, ConstraintSpecKind, GeneratedSpec, IdentitySpec, PartitionKeySpec,
};
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{GeneratedKind, IdentityKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{
    ColumnDef, ColumnOption, ColumnOptionDef, CreateTable, Expr, GeneratedAs,
    GeneratedExpressionMode, SequenceOptions as AstSequenceOption, TableConstraint,
};

use super::super::context::{Binder, ExprCtx};
use super::super::ddl_constraint::{self, ConstraintTableCtx};
use super::super::ddl_like::{self, LikeSource};
use super::super::ddl_objects::bind_sequence_options;
use super::super::inline_volatility::inlined_volatility;
use super::super::stored;
use super::{
    attnum_index, check_virtual_generated_security, check_virtual_generated_type, column_error,
    set_implied_not_null, syntax_near, user_function_name, ColumnList,
};
use crate::diag;
use crate::table_layout::{Clause, TableElement, TableLayout};

pub(super) struct ColumnTransform<'a> {
    pub def: &'a ColumnDef,
    pub written: Option<&'a TableElement>,
    pub ct: &'a CreateTable,
    pub typed: bool,
    pub table: &'a str,
    pub entry: usize,
}

/// The clause rules of a column definition (`transformColumnDefinition`): conflicts, NOT NULL, COLLATE and
/// identity. Errors point at the clause. Expressions are bound later, by [`bind_column_exprs`].
pub(super) fn transform_column(
    b: &mut Binder,
    col: ColumnTransform<'_>,
    list: &mut ColumnList,
) -> Result<()> {
    let ColumnTransform { def, written, ct, typed, table, entry } = col;
    let Some(column) = list.written.get(entry).and_then(|i| list.columns.get_mut(*i)) else {
        return Err(PgError::internal("column definition without a column"));
    };
    let name = column.name.clone();
    let serial = column.serial.is_some();
    let positions: Option<Vec<u32>> = written
        .filter(|w| w.clauses.len() == def.options.len())
        .map(|w| w.clauses.iter().map(|c| c.pos).collect());
    let (mut saw_null, mut need_not_null, mut saw_default) = (false, serial, false);
    let (mut saw_identity, mut saw_generated) = (false, false);
    let conflicting = "conflicting NULL/NOT NULL declarations";
    // A sequence or key that needs the not-null constraint needs one children inherit.
    for (i, opt) in def.options.iter().enumerate() {
        let pos = positions.as_ref().and_then(|p| p.get(i)).copied();
        let error = |msg: &str| Err(diag::with_position(column_error(msg, &name, table), pos));
        let unsupported = |what: &str| {
            Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} are not supported on typed tables")))
        };
        match &opt.option {
            ColumnOption::Null => {
                if need_not_null || column.not_null.is_some() {
                    return error(conflicting);
                }
                saw_null = true;
            }
            ColumnOption::NotNull => {
                if saw_null {
                    return error(conflicting);
                }
                let no_inherit = written.and_then(|w| w.clauses.get(i)).is_some_and(|c| c.attrs.no_inherit);
                if no_inherit && ct.partition_by.is_some() {
                    return Err(errors::partitioned_not_null_no_inherit());
                }
                let name = opt.name.as_ref().map(|n| b.ident(n));
                mark_not_null(column, name, no_inherit, needs_inherited_not_null(serial, &def.options))?;
            }
            ColumnOption::Default(_) => {
                if saw_default {
                    return error("multiple default values specified");
                }
                saw_default = true;
            }
            ColumnOption::Collation(cname) => {
                let qn = b.qual(cname)?;
                let pos = super::super::expr::collate_keyword_before(b.src, cname).or(qn.pos);
                let ty = column.type_id;
                if !TypeEnv::type_info(b.env, ty.oid).is_some_and(|info| info.is_collatable()) {
                    return Err(diag::with_position(
                        PgError::new(
                            SqlState::DATATYPE_MISMATCH,
                            format!("collations are not supported by type {}", b.type_name(ty)),
                        ),
                        pos,
                    ));
                }
                let oid =
                    b.env.collation_oid(qn.schema.as_deref(), &qn.name).map_err(|e| diag::with_position(e, pos))?;
                column.collation = Some(oid);
            }
            ColumnOption::Generated { generation_expr: Some(_), .. } => {
                if typed {
                    return unsupported("generated columns");
                }
                if saw_generated {
                    return error("multiple generation clauses specified");
                }
                saw_generated = true;
            }
            ColumnOption::Generated { generated_as, sequence_options, .. } => {
                if typed {
                    return unsupported("identity columns");
                }
                if ct.partition_of.is_some() {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "identity columns are not supported on partitions",
                    ));
                }
                if saw_identity {
                    return error("multiple identity specifications");
                }
                if saw_null {
                    return error(conflicting);
                }
                saw_identity = true;
                need_not_null = true;
                let oid: Oid = column.type_id.oid;
                if oid != oids::INT2 && oid != oids::INT4 && oid != oids::INT8 {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "identity column type must be smallint, integer, or bigint",
                    ));
                }
                let kind = match generated_as {
                    GeneratedAs::Always => IdentityKind::Always,
                    GeneratedAs::ByDefault => IdentityKind::ByDefault,
                    GeneratedAs::ExpStored => return Err(syntax_near("GENERATED", pos)),
                };
                let (seq, sequence_name, logged) = identity_option_list(b, sequence_options.as_deref())?;
                let mut options = bind_sequence_options(b, &seq, oid, None)?;
                options.logged = logged;
                column.identity = Some(IdentitySpec { kind, options, sequence_name });
            }
            ColumnOption::PrimaryKey(_) => {
                if saw_null {
                    return error(conflicting);
                }
                need_not_null = true;
            }
            ColumnOption::Unique(_) | ColumnOption::ForeignKey(_) | ColumnOption::Check(_) => {}
            // COMMENT, ON UPDATE, CHARACTER SET, MATERIALIZED, EPHEMERAL, ALIAS, MySQL/ClickHouse/BigQuery
            // options: PostgreSQL's grammar has no such column clause.
            _ => return Err(syntax_near(&opt.option.to_string(), None)),
        }
        if saw_default && saw_identity {
            return error("both default and identity specified");
        }
        if saw_default && saw_generated {
            return error("both default and generation expression specified");
        }
        if saw_identity && saw_generated {
            return error("both identity and generation expression specified");
        }
    }
    // The nextval() default of a serial column comes after the written clauses and has no position.
    if serial {
        let conflict = if saw_default {
            Some("multiple default values specified")
        } else if saw_identity {
            Some("both default and identity specified")
        } else if saw_generated {
            Some("both default and generation expression specified")
        } else {
            None
        };
        if let Some(msg) = conflict {
            return Err(column_error(msg, &name, table));
        }
    }
    if saw_identity {
        set_implied_not_null(column);
    }
    Ok(())
}

/// A constraint of the statement, bound in the phase PostgreSQL processes its kind.
pub(super) struct PendingConstraint<'a> {
    pos: Option<u32>,
    clause: Option<&'a Clause>,
    source: ConstraintSource<'a>,
}

enum ConstraintSource<'a> {
    Column { column: String, option: &'a ColumnOptionDef },
    Table(&'a TableConstraint),
}

impl PendingConstraint<'_> {
    pub(super) fn is_key(&self) -> bool {
        match &self.source {
            ConstraintSource::Column { option, .. } => {
                matches!(option.option, ColumnOption::PrimaryKey(_) | ColumnOption::Unique(_))
            }
            ConstraintSource::Table(tc) => matches!(tc, TableConstraint::PrimaryKey(_) | TableConstraint::Unique(_)),
        }
    }

    pub(super) fn is_foreign_key(&self) -> bool {
        match &self.source {
            ConstraintSource::Column { option, .. } => matches!(option.option, ColumnOption::ForeignKey(_)),
            ConstraintSource::Table(tc) => matches!(tc, TableConstraint::ForeignKey(_)),
        }
    }

    pub(super) fn bind(&self, b: &mut Binder, tctx: &ConstraintTableCtx) -> Result<Option<ConstraintSpec>> {
        let spec = match &self.source {
            ConstraintSource::Column { column, option } => {
                ddl_constraint::bind_column_constraint(b, column, option.name.as_ref(), &option.option, tctx)?
            }
            ConstraintSource::Table(tc) => Some(ddl_constraint::bind_table_constraint(b, tc, tctx)?),
        };
        Ok(spec.map(|mut s| {
            place_constraint_clause(&mut s, self.clause);
            s
        }))
    }
}

/// `NOT NULL [NO INHERIT]` of a column (PG `transformColumnDefinition`). `inheritable`: the column has a
/// clause that needs a constraint which is inherited.
pub(in crate::binder) fn mark_not_null(column: &mut ColumnSpec, name: Option<String>, no_inherit: bool, inheritable: bool) -> Result<()> {
    let conflict = |column: &ColumnSpec| {
        Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            format!("conflicting NO INHERIT declarations for not-null constraints on column \"{}\"", column.name),
        ))
    };
    if no_inherit && inheritable {
        return conflict(column);
    }
    let Some(prior) = &mut column.not_null else {
        column.not_null = Some(name);
        column.not_null_no_inherit = no_inherit;
        return Ok(());
    };
    if let (Some(prior), Some(name)) = (&*prior, &name)
        && prior != name {
            return Err(PgError::internal(format!("conflicting not-null constraint names \"{prior}\" and \"{name}\"")));
        }
    if prior.is_none() {
        *prior = name;
    }
    if column.not_null_no_inherit != no_inherit {
        return conflict(column);
    }
    Ok(())
}

/// Does a clause of the column need a NOT NULL constraint that is inherited?
pub(in crate::binder) fn needs_inherited_not_null(serial: bool, options: &[ColumnOptionDef]) -> bool {
    serial
        || options.iter().any(|o| {
            matches!(o.option, ColumnOption::PrimaryKey(_) | ColumnOption::Generated { generation_expr: None, .. })
        })
}

/// Gives a constraint the `WITH (...)` and `USING INDEX TABLESPACE name` written for its index, and the
/// attributes that follow a CHECK or NOT NULL constraint.
pub(in crate::binder) fn place_constraint_clause(spec: &mut ConstraintSpec, clause: Option<&Clause>) {
    if let Some(clause) = clause {
        if let ConstraintSpecKind::Check { no_inherit, .. } | ConstraintSpecKind::NotNull { no_inherit, .. } = &mut spec.kind {
            *no_inherit |= clause.attrs.no_inherit;
        }
        if let (ConstraintSpecKind::Check { .. }, Some(enforced)) = (&spec.kind, clause.attrs.enforced) {
            spec.enforced = enforced;
            // A NOT ENFORCED constraint is always created NOT VALID.
            spec.not_valid = !enforced;
        }
        spec.index_options.clone_from(&clause.index_options);
        spec.index_tablespace.clone_from(&clause.index_tablespace);
    }
}

/// The constraints of the statement in written order (sqlparser keeps column and table constraints apart).
pub(super) fn pending_constraints<'a>(
    ct: &'a CreateTable,
    layout: &'a TableLayout,
    columns: &[ColumnSpec],
    written: &[usize],
) -> Vec<PendingConstraint<'a>> {
    let mut out = Vec::new();
    for (i, def) in ct.columns.iter().enumerate() {
        let Some(column) = written.get(i).and_then(|c| columns.get(*c)) else { continue };
        let clauses = layout.column(i).map(|w| w.clauses.as_slice()).filter(|c| c.len() == def.options.len());
        for (j, option) in def.options.iter().enumerate() {
            if !matches!(
                option.option,
                ColumnOption::PrimaryKey(_) | ColumnOption::Unique(_) | ColumnOption::ForeignKey(_) | ColumnOption::Check(_)
            ) {
                continue;
            }
            let clause = clauses.and_then(|c| c.get(j));
            out.push(PendingConstraint {
                pos: clause.map(|c| c.pos),
                clause,
                source: ConstraintSource::Column { column: column.name.clone(), option },
            });
        }
    }
    for (i, tc) in ct.constraints.iter().enumerate() {
        let clause = layout.constraint(i).and_then(|e| e.clauses.first());
        out.push(PendingConstraint {
            pos: clause.map(|c| c.pos),
            clause,
            source: ConstraintSource::Table(tc),
        });
    }
    if out.iter().all(|p| p.pos.is_some()) {
        out.sort_by_key(|p| p.pos);
    }
    out
}

/// Every PRIMARY KEY and UNIQUE constraint of a partitioned table names each partition key column (the
/// catalog's `check_partitioned_unique` makes the same check for every index; this is the early copy that
/// keeps CREATE TABLE's order). Expression keys are left to the catalog check.
pub(super) fn check_unique_keys_cover_partition_key(constraints: &[ConstraintSpec], key: &PartitionKeySpec, table: &str) -> Result<()> {
    for c in constraints {
        let (what, columns) = match &c.kind {
            ConstraintSpecKind::PrimaryKey { columns, .. } => ("PRIMARY KEY", columns),
            ConstraintSpecKind::Unique { columns, .. } => ("UNIQUE", columns),
            _ => continue,
        };
        for column in key.items.iter().filter_map(|item| item.column.as_ref()) {
            if !columns.contains(column) {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "unique constraint on partitioned table must include all partitioning columns",
                )
                .with_detail(format!(
                    "{what} constraint on table \"{table}\" lacks column \"{column}\" which is part of the partition key."
                )));
            }
        }
    }
    Ok(())
}

/// PRIMARY KEY and UNIQUE constraints (`transformIndexConstraints`); errors point at the constraint.
pub(super) fn bind_key_constraints(
    b: &mut Binder,
    pending: &[PendingConstraint],
    tctx: &ConstraintTableCtx,
) -> Result<Vec<ConstraintSpec>> {
    let mut out: Vec<ConstraintSpec> = Vec::new();
    for p in pending.iter().filter(|p| p.is_key()) {
        let at = |e: PgError| match e.sqlstate {
            SqlState::DUPLICATE_COLUMN | SqlState::DATATYPE_MISMATCH => diag::with_position(e, p.pos),
            _ => e,
        };
        let Some(spec) = p.bind(b, tctx).map_err(at)? else { continue };
        let (columns, include) = match &spec.kind {
            ConstraintSpecKind::PrimaryKey { columns, include } => {
                if out.iter().any(|c| matches!(c.kind, ConstraintSpecKind::PrimaryKey { .. })) {
                    return Err(diag::with_position(errors::multiple_primary_keys(&tctx.table_name), p.pos));
                }
                (columns, include)
            }
            ConstraintSpecKind::Unique { columns, include, .. } => (columns, include),
            _ => continue,
        };
        for c in columns.iter().chain(include) {
            if tctx.columns.iter().any(|(n, _)| n == c) {
                continue;
            }
            if is_system_column_name(c) {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "index creation on system columns is not supported",
                ));
            }
            return Err(diag::with_position(errors::key_column_does_not_exist(c), p.pos));
        }
        out.push(spec);
    }
    Ok(merge_equal_keys(out))
}

/// `transformIndexConstraints` creates one index for constraints over the same key (`PRIMARY KEY (a),
/// UNIQUE (a)`): the primary key, else the first one, stays and takes the other's name if it has none.
fn merge_equal_keys(mut specs: Vec<ConstraintSpec>) -> Vec<ConstraintSpec> {
    type IndexKey<'a> = (&'a [String], &'a [String], bool, bool, bool, bool);
    fn key(c: &ConstraintSpec) -> Option<IndexKey<'_>> {
        let (columns, include, nulls) = match &c.kind {
            ConstraintSpecKind::PrimaryKey { columns, include } => (columns, include, false),
            ConstraintSpecKind::Unique { columns, include, nulls_not_distinct } => (columns, include, *nulls_not_distinct),
            _ => return None,
        };
        Some((columns, include, nulls, c.deferrable, c.initially_deferred, c.period))
    }
    specs.sort_by_key(|c| !matches!(c.kind, ConstraintSpecKind::PrimaryKey { .. }));
    let mut out: Vec<ConstraintSpec> = Vec::with_capacity(specs.len());
    for spec in specs {
        match out.iter_mut().find(|o| key(o) == key(&spec)) {
            Some(prior) => prior.name = prior.name.take().or(spec.name),
            None => out.push(spec),
        }
    }
    out
}

/// Defaults and generation expressions of every local column, in column order (`AddRelationNewConstraints`).
pub(super) fn bind_column_exprs(
    b: &mut Binder,
    ct: &CreateTable,
    likes: &[LikeSource],
    columns: &mut [ColumnSpec],
    written: &[usize],
    like_of: &[(usize, usize)],
    scope: &[(String, TypeId)],
) -> Result<()> {
    let is_generated =
        |d: &ColumnDef| d.options.iter().any(|o| matches!(o.option, ColumnOption::Generated { generation_expr: Some(_), .. }));
    let mut generated: Vec<String> = Vec::new();
    for (def, i) in ct.columns.iter().zip(written) {
        if is_generated(def) {
            generated.extend(columns.get(*i).map(|c| c.name.clone()));
        }
    }
    for &(column, like) in like_of {
        if let (Some(column), Some(source)) = (columns.get(column), likes.get(like))
            && source.options.generated && source.rel.column_by_name(&column.name).is_some_and(|c| c.generated.is_some()) {
                generated.push(column.name.clone());
            }
    }
    for (i, column) in columns.iter_mut().enumerate() {
        if let Some((_, like)) = like_of.iter().find(|(c, _)| *c == i) {
            if let Some(source) = likes.get(*like) {
                ddl_like::like_defaults(b, source, scope, column)?;
            }
            continue;
        }
        let Some(def) = written.iter().position(|w| *w == i).and_then(|d| ct.columns.get(d)) else { continue };
        for opt in &def.options {
            match &opt.option {
                ColumnOption::Default(expr) => bind_default(b, expr, column, scope)?,
                ColumnOption::Generated { generation_expr: Some(expr), generation_expr_mode, .. } => {
                    let stored = matches!(generation_expr_mode, Some(GeneratedExpressionMode::Stored));
                    bind_generated(b, expr, stored, column, scope, &generated)?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn scope_name(scope: &[(String, TypeId)], attnum: i16) -> Option<String> {
    attnum_index(attnum).and_then(|i| scope.get(i)).map(|(n, _)| n.clone())
}

fn bind_default(b: &mut Binder, expr: &Expr, column: &mut ColumnSpec, scope: &[(String, TypeId)]) -> Result<()> {
    let mut refs: Vec<i16> = Vec::new();
    let names = |a: i16| scope_name(scope, a);
    let (bound, stored_default) = stored::bind_ddl_column_default(
        b,
        expr,
        column.type_id,
        stored::DdlDefaultTarget { table: None, column: &column.name, strip_pos: false },
        &mut refs,
        &names,
    )?;
    stored::reject_regrole_constants(&bound)?;
    column.default = Some(stored_default);
    Ok(())
}

/// A generation expression reads no generated column (PG `check_nested_generated`).
pub(in crate::binder) fn reject_generated_refs(
    bound: &crate::ir::BoundExpr,
    refs: &[i16],
    names: &dyn Fn(i16) -> Option<String>,
    is_generated: &dyn Fn(i16, &str) -> bool,
) -> Result<()> {
    let Some((attnum, name)) =
        refs.iter().filter_map(|a| names(*a).map(|n| (*a, n))).find(|(a, n)| is_generated(*a, n))
    else {
        return Ok(());
    };
    // The error position is the offending column reference (PG ParseState location).
    let mut ref_pos: Option<u32> = None;
    bound.walk(&mut |x| {
        if ref_pos.is_none()
            && let crate::ir::ExprKind::Column(c) = &x.kind
                && c.levels_up == 0 && c.attnum == attnum && c.pos > 0 {
                    ref_pos = Some(c.pos);
                }
        ref_pos.is_none()
    });
    Err(diag::with_position(
        PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("cannot use generated column \"{name}\" in column generation expression"),
        )
        .with_detail("A generated column cannot reference another generated column."),
        ref_pos,
    ))
}

/// `GENERATED ALWAYS AS (expr) [STORED|VIRTUAL]`. `generated` names the statement's generated columns,
/// which the expression may not use.
fn bind_generated(
    b: &mut Binder,
    expr: &Expr,
    is_stored: bool,
    column: &mut ColumnSpec,
    scope: &[(String, TypeId)],
    generated: &[String],
) -> Result<()> {
    if !is_stored {
        check_virtual_generated_type(b.env, &column.name, column.type_id.oid)?;
    }
    let mut refs: Vec<i16> = Vec::new();
    let names = |a: i16| scope_name(scope, a);
    // The table does not exist yet: column references are recorded against the SELF_REL placeholder,
    // rewritten to the new OID by the catalog (PG records the generation expression's column dependencies
    // as Normal edges).
    let (bound, stored_gen) = stored::bind_ddl_expr(
        b,
        expr,
        ExprCtx::generated(),
        Some(column.type_id),
        Some(pgarbor_catalog::ddl::spec::SELF_REL),
        &mut refs,
        &names,
    )?;
    reject_generated_refs(&bound, &refs, &names, &|_, name| generated.iter().any(|g| g == name))?;
    if inlined_volatility(b, &bound)? != Volatility::Immutable {
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "generation expression is not immutable"));
    }
    if !is_stored {
        let mut e = expr;
        while let Expr::Nested(inner) = e {
            e = inner;
        }
        // PG points at the offending node; for a function that is where its name is written.
        let pos = user_function_name(&bound).and_then(|name| {
            let mut at = None;
            let _ = sqlparser::ast::visit_expressions(e, |node| {
                let named = matches!(node, Expr::Function(f) if f.name.0.last()
                    .and_then(|p| p.as_ident()).is_some_and(|i| i.value.eq_ignore_ascii_case(&name)));
                if named {
                    at = b.pos(node);
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            });
            at
        });
        check_virtual_generated_security(&bound, pos.or_else(|| b.pos(e)))?;
    }
    let kind = if is_stored { GeneratedKind::Stored } else { GeneratedKind::Virtual };
    column.generated = Some(GeneratedSpec { kind, expr: stored_gen });
    Ok(())
}

/// The identity option list of the next `AS IDENTITY` in the statement: the parsed group from
/// `identity_opts` (its options and `SEQUENCE NAME`), or, when the statement was not extracted, the
/// sqlparser option list with no name.
pub(in crate::binder) fn identity_option_list(
    b: &mut Binder,
    ast_options: Option<&[AstSequenceOption]>,
) -> Result<(Vec<AstSequenceOption>, Option<String>, Option<bool>)> {
    match b.identity_groups.pop_front() {
        Some(g) => {
            if let Some(too_many) = &g.sequence_too_many_parts {
                return Err(PgError::syntax(
                    format!("improper relation name (too many dotted names): {too_many}"),
                    None,
                ));
            }
            // PG 18.7 `parse_utilcmd.c:441-455,518` silently drops `rv->catalogname` on a 3-part
            // `SEQUENCE NAME` instead of raising a cross-database error.
            let _ = &g.sequence_catalog;
            // PG 18 resolves the table by its name in the sequence's schema, so a schema that is not
            // the table's own fails as an unknown relation (42P01), not as a schema mismatch.
            if let Some(schema) = &g.sequence_schema {
                let table_schema = b.scratch.get("identity_schema").map(String::as_str);
                if table_schema != Some(schema.as_str()) {
                    let table = b.scratch.get("identity_relname").cloned().unwrap_or_default();
                    return Err(pgarbor_catalog::errors::relation_does_not_exist(Some(schema), &table));
                }
            }
            Ok((g.options, g.sequence_name, g.logged))
        }
        None => Ok((ast_options.map(|o| o.to_vec()).unwrap_or_default(), None, None)),
    }
}
