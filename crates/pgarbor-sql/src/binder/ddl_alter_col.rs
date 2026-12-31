//! Column definition binding and ADD / DROP / RENAME COLUMN sub-command binders for `ddl_alter`.

use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, GeneratedSpec, IdentitySpec, SerialKind};
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{GeneratedKind, IdentityKind};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::{
    ColumnDef, ColumnOption, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, GeneratedAs,
    GeneratedExpressionMode, Ident, MySQLColumnPosition, ObjectNamePart, Value,
};

use super::super::context::{Binder, ExprCtx};
use super::super::ddl_constraint::{bind_column_constraint, ConstraintTableCtx};
use super::super::ddl_table::{
    identity_option_list, mark_not_null, needs_inherited_not_null, place_constraint_clause,
    reject_generated_refs,
};
use super::super::inline_volatility::inlined_volatility;
use super::super::stored::{
    bind_alter_generated_expr, bind_ddl_expr, bind_stored_default, reject_regrole_constants,
};
use super::super::target_table::type_default;
use super::super::types::{custom_type_pos, is_pseudo_type, resolve_data_type};
use super::perm::{fill_existing_rows, option_keyword, seq_options, serial_kind};
use super::{
    bind_collation, dropped_placeholder, is_system_column, no_names, scope_col_name, syntax_at,
    with_new_column, with_table_scope, without_position, EvCol, Evolving,
};
use crate::ir::AlterTableCmd;
use crate::table_layout::{ConstraintAttrs, SyntaxMarker};

// ---------------------------------------------------------------------------------------------
// Column definitions (ADD COLUMN): the CREATE TABLE column algorithm, copied (ddl_table is another
// lease).
// ---------------------------------------------------------------------------------------------

struct BoundColDef {
    spec: ColumnSpec,
    /// Column-level constraints (PRIMARY KEY, UNIQUE, REFERENCES, CHECK); emitted after the column.
    constraints: Vec<ConstraintSpec>,
}

/// The attributes written after the `at`-th clause of the column being added.
fn clause_attrs(ev: &Evolving, cd: &ColumnDef, at: usize) -> ConstraintAttrs {
    let clauses = ev.added.as_ref().map(|e| e.clauses.as_slice()).unwrap_or_default();
    clauses.get(at).filter(|_| clauses.len() == cd.options.len()).map(|c| c.attrs).unwrap_or_default()
}

fn bind_column_def(b: &mut Binder, cd: &ColumnDef, ev: &Evolving) -> Result<BoundColDef> {
    let name = b.ident(&cd.name);
    let table = ev.rel_name.clone();
    let base_cols = ev.scope_cols();
    let (type_id, ndims, serial): (TypeId, i32, Option<SerialKind>) =
        match serial_kind(&cd.data_type) {
            Some(kind) => (
                TypeId {
                    oid: kind.type_oid(),
                    typmod: -1,
                },
                0,
                Some(kind),
            ),
            None => {
                let rt = resolve_data_type(b, &cd.data_type, custom_type_pos(b, &cd.data_type))?;
                if is_pseudo_type(rt.id.oid) {
                    return Err(PgError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        format!("column \"{name}\" has pseudo-type {}", b.type_name(rt.id)),
                    ));
                }
                (rt.id, rt.ndims, None)
            }
        };

    let mut spec = ColumnSpec::new(name.clone(), type_id);
    spec.ndims = ndims;
    spec.serial = serial;
    let mut constraints: Vec<ConstraintSpec> = Vec::new();
    let mut has_default = false;
    let mut is_identity = false;
    let mut is_generated = false;

    for (at, od) in cd.options.iter().enumerate() {
        let option = &od.option;
        match option {
            ColumnOption::NotNull => {
                let cname = od.name.as_ref().map(|id| b.ident(id));
                let no_inherit = clause_attrs(ev, cd, at).no_inherit;
                mark_not_null(&mut spec, cname, no_inherit, needs_inherited_not_null(serial.is_some(), &cd.options))?;
            }
            ColumnOption::Null => {
                if spec.not_null.is_some() {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("conflicting NULL/NOT NULL declarations for column \"{name}\" of table \"{table}\""),
                    ));
                }
            }
            ColumnOption::Default(expr) => {
                if is_identity {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("both default and identity specified for column \"{name}\" of table \"{table}\""),
                    ));
                }
                if is_generated {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!(
                            "both default and generation expression specified for column \"{name}\" of table \"{table}\""
                        ),
                    ));
                }
                if has_default {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("multiple default values specified for column \"{name}\" of table \"{table}\""),
                    ));
                }
                let ty = type_id;
                let oid = ev.oid;
                let (bound, stored) = with_table_scope(b, &table, &base_cols, |b| {
                    bind_ddl_expr(
                        b,
                        expr,
                        ExprCtx::column_default(),
                        Some(ty),
                        Some(oid),
                        &mut Vec::new(),
                        &no_names,
                    )
                })?;
                reject_regrole_constants(&bound)?;
                spec.default = Some(stored);
                fill_existing_rows(b, &mut spec, Some(&bound))?;
                has_default = true;
            }
            ColumnOption::Collation(cname) => {
                spec.collation = Some(bind_collation(b, cname, type_id)?);
            }
            ColumnOption::Generated {
                generated_as,
                sequence_options,
                generation_expr,
                generation_expr_mode,
                ..
            } => match generation_expr {
                Some(gexpr) => {
                    if has_default {
                        return Err(PgError::new(
                                SqlState::SYNTAX_ERROR,
                                format!(
                                    "both default and generation expression specified for column \"{name}\" of table \"{table}\""
                                ),
                            ));
                    }
                    // heap.c CheckAttributeType with CHKATYPE_IS_VIRTUAL: a VIRTUAL column needs a plain type.
                    if !matches!(generation_expr_mode, Some(GeneratedExpressionMode::Stored)) {
                        super::super::ddl_table::check_virtual_generated_type(b.env, &name, type_id.oid)?;
                    }
                    let oid = ev.oid;
                    let ty = type_id;
                    let col_names = |attnum: i16| scope_col_name(&base_cols, attnum);
                    let mut refs = Vec::new();
                    let (bound, stored) = with_table_scope(b, &table, &base_cols, |b| {
                        bind_alter_generated_expr(
                            b,
                            gexpr,
                            ExprCtx::generated(),
                            Some(ty),
                            Some(oid),
                            &mut refs,
                            &col_names,
                        )
                    })?;
                    // PG cooks these without the query text: no error position.
                    reject_generated_refs(&bound, &refs, &col_names, &|attnum, _| ev.is_generated(attnum)).map_err(|mut e| {
                        e.position = None;
                        e
                    })?;
                    if inlined_volatility(b, &bound)? != Volatility::Immutable {
                        return Err(PgError::new(
                            SqlState::INVALID_OBJECT_DEFINITION,
                            "generation expression is not immutable",
                        ));
                    }
                    let kind = match generation_expr_mode {
                        Some(GeneratedExpressionMode::Stored) => GeneratedKind::Stored,
                        _ => GeneratedKind::Virtual,
                    };
                    spec.generated = Some(GeneratedSpec { kind, expr: stored });
                    is_generated = true;
                }
                None => {
                    let kind = match generated_as {
                        GeneratedAs::Always => IdentityKind::Always,
                        GeneratedAs::ByDefault => IdentityKind::ByDefault,
                        GeneratedAs::ExpStored => return Err(syntax_at("STORED")),
                    };
                    if has_default {
                        return Err(PgError::new(
                                SqlState::SYNTAX_ERROR,
                                format!("both default and identity specified for column \"{name}\" of table \"{table}\""),
                            ));
                    }
                    if !matches!(type_id.oid, oids::INT2 | oids::INT4 | oids::INT8) {
                        return Err(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            "identity column type must be smallint, integer, or bigint",
                        ));
                    }
                    let (opts, sequence_name, logged) = identity_option_list(b, sequence_options.as_deref())?;
                    let mut options = seq_options(&opts)?;
                    options.logged = logged;
                    spec.identity = Some(IdentitySpec { kind, options, sequence_name });
                    is_identity = true;
                }
            },
            ColumnOption::PrimaryKey(_)
            | ColumnOption::Unique(_)
            | ColumnOption::ForeignKey(_)
            | ColumnOption::Check(_) => {
                let tctx = ConstraintTableCtx {
                    table_name: table.clone(),
                    table_oid: Some(ev.oid),
                    columns: with_new_column(&base_cols, name.as_str(), type_id),
                    schema: None,
                };
                let bound = bind_column_constraint(b, name.as_str(), od.name.as_ref(), option, &tctx);
                let check = matches!(option, ColumnOption::Check(_));
                if let Some(mut c) = bound.map_err(|e| if check { without_position(e) } else { e })? {
                    let clauses = ev.added.as_ref().map(|e| e.clauses.as_slice()).unwrap_or_default();
                    place_constraint_clause(&mut c, clauses.get(at).filter(|_| clauses.len() == cd.options.len()));
                    constraints.push(c);
                }
            }
            other => return Err(syntax_at(option_keyword(other))),
        }
    }

    if serial.is_some() {
        spec.default_is_volatile = true;
        if spec.not_null.is_none() {
            spec.not_null = Some(None);
        }
    } else if !has_default && !is_identity && !is_generated {
        // A column of a type with a DEFAULT: existing rows take the type's default (PG
        // `ATExecAddColumn` uses `get_typdefault`).
        let default = match type_default(b, type_id.oid) {
            Some(stored) => Some(bind_stored_default(b, &stored, ev.oid, ExprCtx::column_default(), &name, type_id)?),
            None => None,
        };
        fill_existing_rows(b, &mut spec, default.as_ref())?;
    }
    Ok(BoundColDef { spec, constraints })
}

// ---------------------------------------------------------------------------------------------
// Sub-command binders
// ---------------------------------------------------------------------------------------------

pub(super) fn cmd_add_column(
    b: &mut Binder,
    ev: &mut Evolving,
    cd: &ColumnDef,
    if_not_exists: bool,
    position: Option<&MySQLColumnPosition>,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    if let Some(p) = position {
        let kw = match p {
            MySQLColumnPosition::First => "FIRST",
            MySQLColumnPosition::After(_) => "AFTER",
        };
        return Err(syntax_at(kw));
    }
    // Existing column: skip binding its default/constraints so 42701 is deferred past CheckTableNotInUse (55006),
    // and IF NOT EXISTS skips them before evaluating expressions that may name that column (PG `ATExecAddColumn`).
    let mut bare;
    let cd = if ev.find(&b.ident(&cd.name)).is_some() {
        bare = cd.clone();
        bare.options.clear();
        &bare
    } else {
        cd
    };
    let mut plain = cd.clone();
    let options = take_column_options(b, &mut plain);
    let BoundColDef { mut spec, constraints } = bind_column_def(b, &plain, ev)?;
    spec.fdw_options = super::super::ddl_ext::option_changes(b, &options);
    let name = spec.name.clone();
    let exists = ev.find(&name).is_some();
    // Defer duplicate-column error (42701) until after exec_alter_table runs CheckTableNotInUse (55006).
    let entry = EvCol {
        name: name.clone(),
        type_id: spec.type_id,
        dropped: false,
        not_null: spec.not_null.is_some(),
        has_default: spec.default.is_some() || spec.serial.is_some(),
        identity: spec.identity.is_some(),
        generated: spec.generated.is_some(),
    };
    // IF NOT EXISTS on an existing column: the catalog raises the NOTICE and nothing else changes.
    out.push(AlterTableCmd::AddColumn {
        spec,
        if_not_exists,
    });
    if exists {
        return Ok(());
    }
    ev.cols.push(entry);
    for c in constraints {
        out.push(AlterTableCmd::AddConstraint(c));
    }
    Ok(())
}

/// Remove the marker of `OPTIONS (..)` from the column definition and return what it carries.
fn take_column_options(b: &Binder, cd: &mut ColumnDef) -> Vec<crate::ext_stmt::OptionElem> {
    let mut options = Vec::new();
    cd.options.retain(|option| {
        let ColumnOption::Check(check) = &option.option else { return true };
        let Expr::Function(call) = check.expr.as_ref() else { return true };
        let marked = matches!(
            call.name.0.as_slice(),
            [ObjectNamePart::Identifier(i)] if b.syntax_marker(i.span) == Some(&SyntaxMarker::AddedColumnOptions)
        );
        let FunctionArguments::List(list) = &call.args else { return !marked };
        if marked {
            let values: Vec<&Expr> = list
                .args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                    _ => None,
                })
                .collect();
            for pair in values.chunks(2) {
                let [Expr::Identifier(name), Expr::Value(value)] = pair else { continue };
                if let Value::SingleQuotedString(value) = &value.value {
                    let action = pgarbor_catalog::ddl::foreign::OptionAction::Add;
                    options.push(crate::ext_stmt::OptionElem { action, name: name.clone(), value: value.clone() });
                }
            }
        }
        !marked
    });
    options
}

pub(super) fn cmd_drop_columns(
    b: &mut Binder,
    ev: &mut Evolving,
    names: &[Ident],
    cascade: bool,
    if_exists: bool,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    for id in names {
        let name = b.ident(id);
        match ev.find(&name) {
            Some(idx) => {
                ev.cols[idx] = EvCol {
                    name: dropped_placeholder((idx + 1) as i16),
                    type_id: TypeId { oid: 0, typmod: -1 },
                    dropped: true,
                    not_null: false,
                    has_default: false,
                    identity: false,
                    generated: false,
                };
                out.push(AlterTableCmd::DropColumn {
                    name,
                    cascade,
                    missing_ok: if_exists,
                });
            }
            None if is_system_column(&name) || if_exists => {
                // System columns: the catalog raises 0A000; missing with IF EXISTS: NOTICE there.
                out.push(AlterTableCmd::DropColumn {
                    name,
                    cascade,
                    missing_ok: if_exists,
                });
            }
            None => {
                return Err(errors::column_of_relation_does_not_exist(
                    &name,
                    &ev.rel_name,
                ))
            }
        }
    }
    Ok(())
}

pub(super) fn cmd_rename_column(
    b: &mut Binder,
    ev: &mut Evolving,
    old_id: &Ident,
    new_id: &Ident,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    let old = b.ident(old_id);
    let new = b.ident(new_id);
    if is_system_column(&old) {
        // The catalog raises 0A000 `cannot rename system column`.
        out.push(AlterTableCmd::RenameColumn { old, new });
        return Ok(());
    }
    let idx = match ev.find(&old) {
        Some(i) => i,
        None => return Err(errors::column_does_not_exist(&old)),
    };
    // The name clash is checked by the catalog for each relation of the inheritance tree, children first (PG
    // `renameatt_internal`), so the error names the first child that clashes, not always this relation.
    ev.cols[idx].name = new.clone();
    out.push(AlterTableCmd::RenameColumn { old, new });
    Ok(())
}
