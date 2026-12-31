//! ALTER COLUMN TYPE, defaults, identity, generated expressions, and column attributes for
//! `ddl_alter`.

use pgarbor_catalog::ddl::alter_column::ColumnAttribute;
use pgarbor_catalog::ddl::spec::{IdentitySpec, SeqBound, SequenceOptions as CatSeqOpts};
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{GeneratedKind, IdentityKind, RelKind, StoredExpr};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{CastContext, Volatility};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::TypeId;
use sqlparser::ast::{
    AlterColumnOperation, DataType, Expr, FunctionArg, FunctionArgExpr, FunctionArguments,
    GeneratedAs, Ident, ObjectName, ObjectNamePart,
};

use super::super::coerce::try_coerce;
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::ddl_table::{identity_option_list, reject_generated_refs};
use super::super::expr::bind_expr;
use super::super::inline_volatility::inlined_volatility;
use super::super::stored::{
    bind_alter_generated_expr, bind_ddl_column_default, bind_stored_expr, reject_regrole_constants,
    store_again, DdlDefaultTarget,
};
use super::super::types::{custom_type_pos, is_pseudo_type, resolve_data_type};
use super::perm::{parse_signed_i64, seq_options};
use super::{
    bind_collation, is_system_column, no_names, quote_ident, scope_col_name, syntax_at,
    transform_ctx, with_row_scope, with_table_scope, Evolving,
};
use crate::diag;
use crate::ir::{AlterTableCmd, BoundExpr, CoercionForm};
use crate::table_layout::{AlterOpMarker, IdentityAlterItem};

/// Whether a column of type `ty` would hold rows of the composite type `rowtype`: directly, through an array, a domain
/// or an attribute of a composite (PG `CheckAttributeType`). The walk is iterative over a visited set: PG's
/// types form no cycles, and a chain of any depth is followed to its end.
fn holds_rows_of(env: &CatalogEnv, ty: Oid, rowtype: Oid) -> bool {
    let mut pending = vec![ty];
    let mut seen = std::collections::HashSet::new();
    while let Some(t) = pending.pop() {
        if t == rowtype {
            return true;
        }
        if !seen.insert(t) {
            continue;
        }
        let Some(info) = TypeEnv::type_info(env, t) else { continue };
        match info.typtype {
            b'd' => pending.push(info.basetype),
            b'c' => {
                if let Some(rel) = env.snapshot().relation(info.relid) {
                    pending.extend(rel.visible_columns().map(|c| c.type_id.oid));
                }
            }
            _ if info.is_array() => pending.push(info.elem),
            _ => {}
        }
    }
    false
}

/// `ALTER COLUMN x TYPE t [USING e]` (module docs). Returns the new column type.
pub(super) fn cmd_alter_column_type(
    b: &mut Binder,
    ev: &Evolving,
    idx: usize,
    col: &str,
    data_type: &DataType,
    using: Option<&Expr>,
    out: &mut Vec<AlterTableCmd>,
) -> Result<TypeId> {
    let old_ty = ev.cols[idx].type_id;
    let attnum = (idx + 1) as i16;
    let rt = resolve_data_type(b, data_type, custom_type_pos(b, data_type))?;
    if is_pseudo_type(rt.id.oid) {
        return Err(PgError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            format!("column \"{col}\" has pseudo-type {}", b.type_name(rt.id)),
        ));
    }
    // PG checks this before the USING expression or the cast is looked at.
    let snap = b.env.snapshot().clone();
    if let Some(rowtype) = snap.relation(ev.oid).map(|r| r.rowtype).filter(|t| *t != 0)
        && holds_rows_of(b.env, rt.id.oid, rowtype) {
            let name = b.type_name(TypeId::of(rowtype));
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("composite type {name} cannot be made a member of itself"),
            ));
        }
    let new_ty = rt.id;
    // USING reads the rows as they are before the statement (PG transforms it in the preparation phase).
    let scope = Evolving::load(b.env, ev.oid, &ev.rel_name).scope_cols();
    let (collate, using) = split_type_collation(b, using);
    let new_collation = match &collate {
        Some(name) => Some(bind_collation(b, name, new_ty)?),
        None => None,
    };

    // The USING expression (bound against the table) or the implicit conversion of the old value.
    let using_bound: Option<BoundExpr> = match using {
        None => None,
        Some(e) => {
            if b.env.snapshot().inheritance_tree(ev.oid).len() > 1 {
                b.scratch.insert(super::super::scope::INHERITED_USING, String::new());
            }
            let bound = with_row_scope(b, &ev.rel_name, &scope, |b| {
                // The rewrite reads old rows under the new row type (PG refuses that at run time, 42804).
                b.scope_mut()?.row_type = None;
                let mut bound = bind_expr(b, e, transform_ctx())?;
                super::super::collation::assign_over_relation(b, ev.oid, &mut bound)?;
                Ok(bound)
            });
            b.scratch.remove(super::super::scope::INHERITED_USING);
            Some(bound?)
        }
    };
    let had_using = using.is_some();
    let generated = generated_kind(b, ev.oid, col);
    if generated == Some(GeneratedKind::Virtual) {
        super::super::ddl_table::check_virtual_generated_type(b.env, col, new_ty.oid)?;
    }
    // PG `ATPrepAlterColumnType`: only a table has the storage that a USING expression is rewritten into.
    let storage = b.env.snapshot().relation(ev.oid).is_some_and(|r| matches!(r.kind, RelKind::Table | RelKind::PartitionedTable));
    if had_using && !storage && generated != Some(GeneratedKind::Virtual) {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", ev.rel_name)));
    }
    // PG prepares the same command for every inheritor, a foreign one among them.
    if had_using && generated != Some(GeneratedKind::Virtual) {
        let snap = b.env.snapshot();
        let foreign = snap.inheritance_tree(ev.oid).into_iter().skip(1).filter_map(|t| snap.relation(t));
        if let Some(child) = foreign.into_iter().find(|r| r.kind == RelKind::ForeignTable) {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", child.name)));
        }
    }
    // Nothing of a foreign table is converted here, so PG looks for no cast.
    let converts = storage || generated.is_some();
    // A stored generated column is computed anew from its expression, not converted from its old value.
    let generation = match generated {
        Some(GeneratedKind::Stored) => {
            let snap = b.env.snapshot().clone();
            match snap.relation(ev.oid).and_then(|r| r.column_by_name(col)).and_then(|c| c.default.as_ref()) {
                Some(d) => Some(bind_stored_expr(b, &d.expr, ev.oid, ExprCtx::check())?),
                None => None,
            }
        }
        _ => None,
    };
    let arg_expr = match using_bound.or(generation) {
        Some(x) => x,
        None => BoundExpr::column(0, 1, attnum, old_ty),
    };
    let arg = BoundArg::new(arg_expr, None);
    let coercion = match converts {
        true => try_coerce(b, &arg, new_ty, CastContext::Assignment, CoercionForm::Implicit)?.map(Some),
        false => Some(None),
    };
    let coerced = match coercion {
        Some(e) => e,
        None => {
            let tn = b.type_name(new_ty);
            return Err(if had_using {
                PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("result of USING clause for column \"{col}\" cannot be cast automatically to type {tn}"),
                )
                .with_hint("You might need to add an explicit cast.")
            } else {
                PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("column \"{col}\" cannot be cast automatically to type {tn}"),
                )
                .with_hint(format!(
                    "You might need to specify \"USING {}::{}\".",
                    quote_ident(col),
                    b.type_name_typmod(new_ty)
                ))
            });
        }
    };

    // Nothing of a virtual column is stored.
    let needs_rewrite = generated != Some(GeneratedKind::Virtual)
        && coerced.as_ref().is_some_and(|e| !super::super::ddl_alter_rewrite::keeps_stored_value(b, e, attnum));

    // The column default is re-bound to the new type (PG `RememberAllDependentForRebuilding`), in the
    // table and in every inheritor: an inheritor may have a default of its own.
    let mut new_default: Option<Option<StoredExpr>> = None;
    let mut inheritor_defaults: Vec<(Oid, StoredExpr)> = Vec::new();
    if old_ty != new_ty {
        let snap = b.env.snapshot().clone();
        let own = snap.relation(ev.oid).and_then(|r| r.columns.get(idx)).and_then(|c| c.default.as_ref());
        if let Some(d) = own.filter(|_| ev.cols[idx].has_default) {
            new_default = Some(Some(retyped_default(b, &d.expr, ev.oid, col, new_ty)?));
        }
        for child in snap.inheritance_tree(ev.oid).into_iter().skip(1) {
            let default = snap.relation(child).and_then(|r| r.column_by_name(col)).and_then(|c| c.default.as_ref());
            if let Some(d) = default {
                inheritor_defaults.push((child, retyped_default(b, &d.expr, child, col, new_ty)?));
            }
        }
    }

    out.push(AlterTableCmd::AlterColumnType {
        column: col.to_string(),
        new_type: new_ty,
        new_collation,
        new_ndims: rt.ndims,
        using: coerced,
        new_default,
        inheritor_defaults,
        needs_rewrite,
    });
    Ok(new_ty)
}

/// Separate the `COLLATE` name the parser folded into USING
/// (`crate::table_layout::SyntaxMarker::AlterTypeCollate`) from the written USING expression.
fn split_type_collation<'a>(b: &Binder, using: Option<&'a Expr>) -> (Option<ObjectName>, Option<&'a Expr>) {
    use sqlparser::ast::{FunctionArgExpr, FunctionArguments};
    let Some(Expr::Function(f)) = using else { return (None, using) };
    let marked = f.name.0.len() == 1
        && f.name.0[0]
            .as_ident()
            .is_some_and(|i| b.syntax_marker(i.span) == Some(&crate::table_layout::SyntaxMarker::AlterTypeCollate));
    let FunctionArguments::List(list) = &f.args else { return (None, using) };
    if !marked {
        return (None, using);
    }
    let mut args = list.args.iter().filter_map(|a| match a {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
        _ => None,
    });
    let name = args.next().and_then(|e| match e {
        Expr::Identifier(i) => Some(ObjectName::from(vec![i.clone()])),
        Expr::CompoundIdentifier(parts) => Some(ObjectName::from(parts.clone())),
        _ => None,
    });
    (name, args.next())
}

/// The stored default `stored` of `table`, coerced to the new type of its column.
fn retyped_default(b: &mut Binder, stored: &StoredExpr, table: Oid, col: &str, new_ty: TypeId) -> Result<StoredExpr> {
    // A generation expression reads its row; a default reads nothing.
    let relation = b.env.snapshot().relation(table);
    let generated = relation.and_then(|r| r.column_by_name(col)).is_some_and(|c| c.generated.is_some());
    let columns: Vec<(i16, String)> =
        relation.map(|r| r.columns.iter().map(|c| (c.attnum, c.name.clone())).collect()).unwrap_or_default();
    let names = |attnum: i16| columns.iter().find(|(a, _)| *a == attnum).map(|(_, n)| n.clone());
    let clause = if generated { ExprCtx::generated() } else { ExprCtx::column_default() };
    let bound = bind_stored_expr(b, stored, table, clause)?;
    let arg = BoundArg::new(bound, None);
    match try_coerce(b, &arg, new_ty, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(e) => store_again(b, &e, Some(table), &names),
        None => Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("default for column \"{col}\" cannot be cast automatically to type {}", b.type_name(new_ty)),
        )),
    }
}

fn generated_kind(b: &Binder, table: Oid, col: &str) -> Option<GeneratedKind> {
    b.env.snapshot().relation(table).and_then(|r| r.column_by_name(col)).and_then(|c| c.generated)
}

pub(super) fn cmd_alter_column(
    b: &mut Binder,
    ev: &mut Evolving,
    column: &Ident,
    op: &AlterColumnOperation,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    let col = b.ident(column);
    let idx = match ev.find(&col) {
        Some(i) => i,
        None if is_system_column(&col) => {
            let refusal = errors::cannot_alter_system_column(&col);
            // PG finds the column of a type change while it still has the query text.
            return Err(match op {
                AlterColumnOperation::SetDataType { .. } => diag::with_position(refusal, b.pos_span(column.span)),
                _ => refusal,
            });
        }
        None => {
            return Err(errors::column_of_relation_does_not_exist(
                &col,
                &ev.rel_name,
            ))
        }
    };
    match op {
        AlterColumnOperation::SetNotNull => {
            out.push(AlterTableCmd::SetNotNull { column: col });
            ev.cols[idx].not_null = true;
        }
        AlterColumnOperation::DropNotNull => {
            out.push(AlterTableCmd::DropNotNull { column: col });
            ev.cols[idx].not_null = false;
        }
        AlterColumnOperation::SetDefault { value } => {
            if let Some((marker, arg)) = alter_op_marker(b, value) {
                return cmd_alter_marker(b, ev, idx, &col, marker, arg, out);
            }
            let ty = ev.cols[idx].type_id;
            let oid = ev.oid;
            let scope = ev.scope_cols();
            let (bound, stored) = with_table_scope(b, &ev.rel_name, &scope, |b| {
                bind_ddl_column_default(
                    b,
                    value,
                    ty,
                    DdlDefaultTarget { table: Some(oid), column: &col, strip_pos: true },
                    &mut Vec::new(),
                    &no_names,
                )
            })?;
            reject_regrole_constants(&bound)?;
            out.push(AlterTableCmd::SetDefault {
                column: col,
                expr: Some(stored),
            });
            ev.cols[idx].has_default = true;
        }
        AlterColumnOperation::DropDefault => {
            out.push(AlterTableCmd::SetDefault {
                column: col,
                expr: None,
            });
            ev.cols[idx].has_default = false;
        }
        AlterColumnOperation::SetDataType {
            data_type, using, ..
        } => {
            // tablecmds.c ATPrepAlterColumnType: an inherited column cannot be retyped from the child;
            // the error points at the column name.
            let inherited = b
                .env
                .snapshot()
                .relation(ev.oid)
                .and_then(|r| r.column_by_name(&col))
                .is_some_and(|c| c.inh_count > 0);
            if inherited {
                return Err(diag::with_position(
                    PgError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        format!("cannot alter inherited column \"{col}\""),
                    ),
                    b.pos_span(column.span),
                ));
            }
            // Neither is a USING for a generated column, which would not hold what its expression says.
            let generated = generated_kind(b, ev.oid, &col).is_some();
            if generated && using.as_ref().is_some_and(|e| split_type_collation(b, Some(e)).1.is_some()) {
                return Err(diag::with_position(
                    PgError::new(SqlState::INVALID_COLUMN_DEFINITION, "cannot specify USING when altering type of generated column")
                        .with_detail(format!("Column \"{col}\" is a generated column.")),
                    b.pos_span(column.span),
                ));
            }
            // A partition key column is refused before its new type or USING clause is looked at.
            if let Some(rel) = b.env.snapshot().relation(ev.oid) {
                let key = rel.column_by_name(&col).is_some_and(|c| pgarbor_catalog::ddl::alter_table::in_partition_key(rel, c.attnum));
                if key {
                    return Err(diag::with_position(
                        pgarbor_catalog::errors::column_in_partition_key("alter", &col, &ev.rel_name),
                        b.pos_span(column.span),
                    ));
                }
            }
            if ev.is_generated((idx + 1) as i16) && split_type_collation(b, using.as_ref()).1.is_some() {
                return Err(diag::with_position(
                    PgError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        "cannot specify USING when altering type of generated column",
                    )
                    .with_detail(format!("Column \"{col}\" is a generated column.")),
                    b.pos_span(column.span),
                ));
            }
            let new_ty = cmd_alter_column_type(b, ev, idx, &col, data_type, using.as_ref(), out)?;
            ev.cols[idx].type_id = new_ty;
            // PG prepares each inheritor after its parent, and says of the same place what is wrong there.
            let snap = b.env.snapshot();
            let keyed = snap.inheritance_tree(ev.oid).into_iter().skip(1).filter_map(|t| snap.relation(t)).find(|r| {
                let column = r.column_by_name(&col);
                column.is_some_and(|c| pgarbor_catalog::ddl::alter_table::in_partition_key(r, c.attnum))
            });
            if let Some(child) = keyed {
                return Err(diag::with_position(
                    pgarbor_catalog::errors::column_in_partition_key("alter", &col, &child.name),
                    b.pos_span(column.span),
                ));
            }
        }
        AlterColumnOperation::AddGenerated {
            generated_as,
            sequence_options,
        } => {
            let kind = match generated_as {
                Some(GeneratedAs::Always) => IdentityKind::Always,
                Some(GeneratedAs::ByDefault) => IdentityKind::ByDefault,
                _ => return Err(syntax_at("AS")),
            };
            let (opts, sequence_name, logged) = identity_option_list(b, sequence_options.as_deref())?;
            let mut options = seq_options(&opts)?;
            options.logged = logged;
            out.push(AlterTableCmd::AddIdentity {
                column: col,
                identity: IdentitySpec { kind, options, sequence_name },
            });
            ev.cols[idx].identity = true;
        }
    }
    Ok(())
}

/// Look up the typed [`AlterOpMarker`] attached to a `SET DEFAULT` placeholder token.
fn alter_op_marker<'a>(b: &Binder, value: &'a Expr) -> Option<(AlterOpMarker, Option<&'a Expr>)> {
    let (span, arg) = match value {
        Expr::Identifier(id) => (id.span, None),
        Expr::Function(f) => {
            let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else {
                return None;
            };
            let arg = match &f.args {
                FunctionArguments::List(list) => list.args.iter().find_map(|a| match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                    _ => None,
                }),
                _ => None,
            };
            (id.span, arg)
        }
        _ => return None,
    };
    let marker = b.table_layout.as_ref()?.alter_op(span)?.clone();
    Some((marker, arg))
}

/// `ALTER COLUMN c SET GENERATED {ALWAYS | BY DEFAULT}`, `SET <sequence option>` and `RESTART [WITH n]`
/// (PG `ATExecSetIdentity`). The kind (when given) and the sequence options become one `SetIdentity`
/// command; `RESTART` sets `restart`. The catalog reports a column that is not an identity column (55000).
fn cmd_alter_identity(col: &str, items: &[IdentityAlterItem], out: &mut Vec<AlterTableCmd>) -> Result<()> {
    let mut kind = None;
    let mut options = CatSeqOpts::default();
    for item in items {
        match item {
            IdentityAlterItem::Always => kind = Some(IdentityKind::Always),
            IdentityAlterItem::ByDefault => kind = Some(IdentityKind::ByDefault),
            IdentityAlterItem::Increment(s) => options.increment = Some(parse_signed_i64(s)?),
            IdentityAlterItem::Start(s) => options.start = Some(parse_signed_i64(s)?),
            IdentityAlterItem::MinValue(s) => options.minvalue = Some(SeqBound::Value(parse_signed_i64(s)?)),
            IdentityAlterItem::NoMinValue => options.minvalue = Some(SeqBound::Default),
            IdentityAlterItem::MaxValue(s) => options.maxvalue = Some(SeqBound::Value(parse_signed_i64(s)?)),
            IdentityAlterItem::NoMaxValue => options.maxvalue = Some(SeqBound::Default),
            IdentityAlterItem::Cache(s) => options.cache = Some(parse_signed_i64(s)?),
            IdentityAlterItem::Cycle => options.cycle = Some(true),
            IdentityAlterItem::NoCycle => options.cycle = Some(false),
            IdentityAlterItem::Restart(None) => options.restart = Some(None),
            IdentityAlterItem::Restart(Some(s)) => options.restart = Some(Some(parse_signed_i64(s)?)),
        }
    }
    out.push(AlterTableCmd::SetIdentity {
        column: col.to_string(),
        kind,
        options,
    });
    Ok(())
}

/// Dispatch a rewritten `ALTER COLUMN` subcommand from [`TableLayout::alter_ops`].
fn cmd_alter_marker(
    b: &mut Binder,
    ev: &Evolving,
    idx: usize,
    col: &str,
    marker: AlterOpMarker,
    arg: Option<&Expr>,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    match (marker, arg) {
        (AlterOpMarker::IdentityAlter(items), None) => cmd_alter_identity(col, &items, out),
        (AlterOpMarker::ColumnOptions { reset, items }, None) => {
            let attr = if reset { ColumnAttribute::ResetOptions(items) } else { ColumnAttribute::Options(items) };
            out.push(AlterTableCmd::SetColumnAttribute { column: col.to_string(), attr });
            Ok(())
        }
        (AlterOpMarker::SetStatistics(raw), None) => {
            // `SET STATISTICS n` (-1 = default); the catalog checks the range (22023 `statistics target .. is too low`).
            let n = parse_signed_i64(&raw)?;
            let target = i32::try_from(n).map_err(|_| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))?;
            out.push(AlterTableCmd::SetColumnAttribute { column: col.to_string(), attr: ColumnAttribute::Statistics(target) });
            Ok(())
        }
        (AlterOpMarker::SetStorage(mode), None) => {
            // `SET STORAGE mode`; the catalog rejects a non-PLAIN mode for a non-toastable type (0A000).
            let code = match mode.as_str() {
                "plain" => b'p',
                "external" => b'e',
                "extended" => b'x',
                "main" => b'm',
                // The storage of the column's type (PG `GetAttributeStorage`).
                "default" => {
                    let ty = ev.scope_cols().into_iter().find(|(name, _)| name == col).map(|(_, ty)| ty.oid);
                    ty.and_then(|oid| TypeEnv::type_info(b.env, oid)).map_or(b'p', |t| t.storage)
                }
                _ => return Err(syntax_at("")),
            };
            out.push(AlterTableCmd::SetColumnAttribute { column: col.to_string(), attr: ColumnAttribute::Storage(code) });
            Ok(())
        }
        (AlterOpMarker::SetCompression(method), None) => {
            let code = super::super::ddl_alter_other::compression_code(&method)?;
            out.push(AlterTableCmd::SetColumnAttribute { column: col.to_string(), attr: ColumnAttribute::Compression(code) });
            Ok(())
        }
        (AlterOpMarker::SetExpression, Some(value)) => {
            // Only a generated column has an expression to replace; say so before binding the new one.
            let plain = b.env.snapshot().relation(ev.oid).is_some_and(|r| r.column_by_name(col).is_some_and(|c| c.generated.is_none()));
            if plain {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("column \"{col}\" of relation \"{}\" is not a generated column", ev.rel_name),
                ));
            }
            let ty = ev.cols[idx].type_id;
            let oid = ev.oid;
            let scope = ev.scope_cols();
            let col_names = |attnum: i16| scope_col_name(&scope, attnum);
            let mut refs = Vec::new();
            let (bound, stored) = with_table_scope(b, &ev.rel_name, &scope, |b| {
                bind_alter_generated_expr(
                    b,
                    value,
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
            out.push(AlterTableCmd::SetExpression { column: col.to_string(), expr: stored });
            Ok(())
        }
        (AlterOpMarker::DropExpression { missing_ok }, None) => {
            out.push(AlterTableCmd::DropExpression { column: col.to_string(), missing_ok });
            Ok(())
        }
        (AlterOpMarker::DropIdentity { missing_ok }, None) => {
            out.push(AlterTableCmd::DropIdentity { column: col.to_string(), missing_ok });
            Ok(())
        }
        _ => Err(syntax_at("EXPRESSION")),
    }
}
