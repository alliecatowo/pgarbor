//! `CREATE TABLE ... (LIKE source [INCLUDING|EXCLUDING ...])` and `CREATE TABLE ... OF type`
//! (amendment pgarbor-catalog-10-like-and-typed-tables). PG references: `parse_utilcmd.c`
//! (`transformTableLikeClause`, `expandTableLikeClause`, `generateClonedIndexStmt`, `transformOfType`),
//! `tablecmds.c` (`check_of_type`).
//!
//! PG copies names, types and NOT NULL constraints while it transforms the statement, and everything that
//! refers to columns (generation expressions, CHECKs, indexes) once the table exists. The binder does the
//! same in two steps: [`like_columns`] while the column list is built, [`like_objects`] once the final
//! column positions are known. Expressions are the catalog's stored text; only their column dependencies are
//! moved to the new table.
use pgarbor_catalog::ddl::inherit::{reads_whole_row, remap_expr};
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, ConstraintSpecKind, GeneratedSpec, IdentitySpec, IndexKeySpec, IndexSpec, LikeComment,
    LikeObjectSource, LikeObject, SeqBound, SequenceOptions, SELF_REL,
};
use pgarbor_catalog::model::common::{DescriptionKey, ObjClass};
use pgarbor_catalog::model::{acl_mode, Constraint, ConstraintKind, Index, RelKind, Relation};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{errors, ObjectAddress, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::TypeId;
use sqlparser::ast::{DataType, ObjectName};

use super::context::Binder;
use super::type_usage;
use super::types;
use crate::diag;
use crate::table_layout::{LikeClause, LikeOptions};

/// A resolved LIKE clause.
pub(super) struct LikeSource<'r> {
    pub rel: &'r Relation,
    pub options: LikeOptions,
}

/// Opens the source relation of a LIKE clause (42P01, 42809, 42501, all at its name).
pub(super) fn open_source<'r>(b: &mut Binder<'r>, like: &LikeClause) -> Result<LikeSource<'r>> {
    let qn = b.qual(&like.source)?;
    let at = |e: PgError| diag::with_position(e, Some(like.pos));
    let env = b.env;
    let invalid = |plural: &str| {
        at(errors::operation_not_supported_for(&format!("relation \"{}\" is invalid in LIKE clause", qn.name), plural))
    };
    let oid = match env.resolve_class(qn.schema.as_deref(), &qn.name).map_err(at)? {
        ClassRef::Relation(oid) => oid,
        ClassRef::Index(_) | ClassRef::SystemIndex(_) => return Err(invalid("indexes")),
        ClassRef::Sequence(_) => return Err(invalid("sequences")),
    };
    let rel = env.snapshot().relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
    if rel.kind != RelKind::CompositeType {
        env.check_relation_privilege(rel, acl_mode::SELECT)?;
    }
    Ok(LikeSource { rel, options: like.options })
}

/// 0A000 when an expression copied from `rel` uses its whole row (PG `map_variable_attnos`).
fn reject_whole_row(e: &StoredExpr, rel: &Relation, what: impl FnOnce() -> String) -> Result<()> {
    if reads_whole_row(e, rel.oid) {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot convert whole-row table reference")
            .with_detail(what()));
    }
    Ok(())
}

/// Moves the column dependencies of `e` from `rel` to the table being created, whose columns are `scope`.
/// The user needs USAGE on the types that it names.
fn move_expr(b: &Binder, e: &StoredExpr, rel: &Relation, scope: &[(String, TypeId)]) -> Result<StoredExpr> {
    type_usage::require(b.env, &type_usage::copied(b, e, rel.oid)?)?;
    Ok(remap(e, rel, scope))
}

/// [`move_expr`] for a key or the predicate of an index.
fn move_index_expr(b: &Binder, e: &StoredExpr, rel: &Relation, scope: &[(String, TypeId)]) -> Result<StoredExpr> {
    type_usage::require_for_index(b.env, &type_usage::copied(b, e, rel.oid)?)?;
    Ok(remap(e, rel, scope))
}

fn remap(e: &StoredExpr, rel: &Relation, scope: &[(String, TypeId)]) -> StoredExpr {
    remap_expr(e, rel.oid, SELF_REL, &|attnum| {
        let name = &rel.column(attnum)?.name;
        scope.iter().position(|(n, _)| n == name).and_then(|i| i16::try_from(i + 1).ok())
    })
}

fn comment_of(b: &Binder, addr: ObjectAddress) -> Option<String> {
    let key = DescriptionKey { objoid: addr.oid, classoid: addr.class.classid(), objsubid: addr.sub_id };
    b.env.snapshot().description(&key).map(str::to_string)
}

/// The columns of a LIKE source with their NOT NULL constraints, identity, storage and comments. Defaults
/// and generation expressions are added by [`like_defaults`].
pub(super) fn like_columns(b: &Binder, src: &LikeSource, comments: &mut Vec<LikeComment>) -> Result<Vec<ColumnSpec>> {
    let snap = b.env.snapshot();
    let o = src.options;
    let mut out = Vec::new();
    for c in src.rel.visible_columns() {
        let mut spec = ColumnSpec::new(c.name.clone(), c.type_id);
        if c.not_null {
            spec.not_null = Some(None);
        }
        spec.collation = (c.collation != 0).then_some(c.collation);
        spec.ndims = c.ndims;
        if o.storage {
            // PG copies attstorage, which is the type's default when the column has no own setting.
            spec.storage = c.storage.or_else(|| pgarbor_types::TypeEnv::type_info(b.env, c.type_id.oid).map(|t| t.storage));
        }
        if o.compression {
            spec.compression = c.compression;
        }
        if o.identity {
            if let Some(id) = &c.identity {
                let seq = snap.sequence(id.sequence).ok_or_else(|| errors::cache_lookup_failed("sequence", id.sequence))?;
                let options = SequenceOptions {
                    type_oid: None,
                    increment: Some(seq.increment),
                    minvalue: Some(SeqBound::Value(seq.min)),
                    maxvalue: Some(SeqBound::Value(seq.max)),
                    start: Some(seq.start),
                    restart: None,
                    cache: Some(seq.cache),
                    cycle: Some(seq.cycle),
                    logged: None,
                };
                spec.identity = Some(IdentitySpec { kind: id.kind, options, sequence_name: None });
            }
        }
        if o.comments {
            if let Some(text) = comment_of(b, ObjectAddress::column(src.rel.oid, c.attnum)) {
                comments.push(LikeComment::Column { name: c.name.clone(), text });
            }
        }
        out.push(spec);
    }
    for con in snap.constraints_of(src.rel.oid) {
        if con.kind != ConstraintKind::NotNull {
            continue;
        }
        let column = con.columns.first().and_then(|a| src.rel.column(*a)).map(|c| c.name.as_str());
        if let Some(spec) = out.iter_mut().find(|s| Some(s.name.as_str()) == column) {
            spec.not_null = Some(Some(con.name.clone()));
            spec.not_null_no_inherit = con.no_inherit;
            if o.comments {
                if let Some(text) = comment_of(b, ObjectAddress::constraint(con.oid)) {
                    comments.push(LikeComment::Constraint { name: con.name.clone(), text });
                }
            }
        }
    }
    Ok(out)
}

/// `INCLUDING DEFAULTS` / `INCLUDING GENERATED`: the default or generation expression of column `name`.
pub(super) fn like_defaults(b: &Binder, src: &LikeSource, scope: &[(String, TypeId)], column: &mut ColumnSpec) -> Result<()> {
    let Some(c) = src.rel.column_by_name(&column.name) else { return Ok(()) };
    let Some(d) = &c.default else { return Ok(()) };
    match c.generated {
        Some(kind) if src.options.generated => {
            reject_whole_row(&d.expr, src.rel, || {
                format!(
                    "Generation expression for column \"{}\" contains a whole-row reference to table \"{}\".",
                    c.name, src.rel.name
                )
            })?;
            column.generated = Some(GeneratedSpec { kind, expr: move_expr(b, &d.expr, src.rel, scope)? });
        }
        None if src.options.defaults => column.default = Some(move_expr(b, &d.expr, src.rel, scope)?),
        _ => {}
    }
    Ok(())
}

/// The CHECK constraints and indexes a LIKE clause copies, in PG's order.
pub(super) fn like_objects(b: &Binder, src: &LikeSource, scope: &[(String, TypeId)]) -> Result<Vec<LikeObject>> {
    let snap = b.env.snapshot();
    let rel = src.rel;
    let mut out = Vec::new();
    if src.options.constraints {
        let mut checks: Vec<&Constraint> =
            snap.constraints_of(rel.oid).into_iter().filter(|c| c.kind == ConstraintKind::Check).collect();
        checks.sort_by(|a, b| a.name.cmp(&b.name));
        for c in checks {
            let expr = c.check.as_ref().ok_or_else(|| PgError::internal("check constraint without an expression"))?;
            reject_whole_row(expr, rel, || {
                format!("Constraint \"{}\" contains a whole-row reference to table \"{}\".", c.name, rel.name)
            })?;
            let mut spec = ConstraintSpec::new(ConstraintSpecKind::Check {
                expr: move_expr(b, expr, rel, scope)?,
                columns: column_names(rel, &c.columns),
                no_inherit: c.no_inherit,
            });
            spec.name = Some(c.name.clone());
            spec.enforced = c.enforced;
            let comment =
                if src.options.comments { comment_of(b, ObjectAddress::constraint(c.oid)) } else { None };
            out.push(LikeObject { source: LikeObjectSource::Constraint(spec), comment });
        }
    }
    if src.options.indexes {
        let mut indexes = snap.indexes_of(rel.oid);
        indexes.sort_by_key(|i| i.oid);
        for ix in indexes {
            let comment = if src.options.comments { comment_of(b, ObjectAddress::relation(ix.oid)) } else { None };
            out.push(LikeObject { source: clone_index(b, rel, ix, scope)?, comment });
        }
    }
    if src.options.statistics {
        let mut objects: Vec<_> = snap.statistics_of(rel.oid).collect();
        objects.sort_by_key(|s| s.oid);
        for s in objects {
            let mut exprs = Vec::with_capacity(s.exprs.len());
            for e in &s.exprs {
                reject_whole_row(e, rel, || {
                    format!("Statistics object \"{}\" contains a whole-row table reference.", s.name)
                })?;
                exprs.push(move_expr(b, e, rel, scope)?);
            }
            let source = LikeObjectSource::Statistics {
                kinds: s.kinds.clone(),
                columns: column_names(rel, &s.keys),
                exprs,
                expr_types: s.expr_types.clone(),
            };
            let comment = if src.options.comments {
                comment_of(b, ObjectAddress::new(ObjClass::Statistic, s.oid))
            } else {
                None
            };
            out.push(LikeObject { source, comment });
        }
    }
    Ok(out)
}

fn column_names(rel: &Relation, attnums: &[i16]) -> Vec<String> {
    attnums.iter().filter_map(|a| rel.column(*a)).map(|c| c.name.clone()).collect()
}

/// PG `generateClonedIndexStmt`: the new index takes its attribute names from the source index, and a name
/// is chosen for it.
fn clone_index(b: &Binder, rel: &Relation, ix: &Index, scope: &[(String, TypeId)]) -> Result<LikeObjectSource> {
    let n_key = usize::from(ix.n_key_columns).min(ix.keys.len());
    let include: Vec<String> = column_names(rel, &ix.keys[n_key..].iter().filter_map(|k| k.column).collect::<Vec<_>>());
    let tablespace = b.env.snapshot().tablespace(ix.tablespace).map(|t| t.name.clone());
    if let Some(con) = ix.constraint {
        let con = b.env.snapshot().constraint(con).ok_or_else(|| errors::cache_lookup_failed("constraint", con))?;
        let kind = match con.kind {
            ConstraintKind::PrimaryKey => ConstraintSpecKind::PrimaryKey { columns: key_names(rel, ix), include },
            ConstraintKind::Unique => ConstraintSpecKind::Unique {
                columns: key_names(rel, ix),
                include,
                nulls_not_distinct: ix.nulls_not_distinct,
            },
            ConstraintKind::Exclusion => {
                let (keys, predicate) = clone_keys(b, rel, ix, scope)?;
                ConstraintSpecKind::Exclusion {
                    method: ix.method,
                    user_am: ix.user_am,
                    keys,
                    operators: con.exclusion_ops.clone(),
                    include,
                    predicate,
                }
            }
            _ => return Err(PgError::internal("index of a constraint that cannot own one")),
        };
        let mut spec = ConstraintSpec::new(kind);
        spec.deferrable = con.deferrable;
        spec.initially_deferred = con.initially_deferred;
        spec.period = con.period;
        spec.index_options = ix.options.clone();
        spec.index_tablespace = tablespace;
        return Ok(LikeObjectSource::Constraint(spec));
    }
    let (keys, predicate) = clone_keys(b, rel, ix, scope)?;
    Ok(LikeObjectSource::Index(IndexSpec {
        table: SELF_REL,
        name: None,
        unique: ix.unique,
        nulls_not_distinct: ix.nulls_not_distinct,
        method: ix.method,
        user_am: ix.user_am,
        keys,
        include,
        predicate,
        options: ix.options.clone(),
        tablespace,
        if_not_exists: false,
        concurrently: false,
        only: false,
    }))
}

fn key_names(rel: &Relation, ix: &Index) -> Vec<String> {
    let n_key = usize::from(ix.n_key_columns).min(ix.keys.len());
    column_names(rel, &ix.keys[..n_key].iter().filter_map(|k| k.column).collect::<Vec<_>>())
}

/// The key columns and predicate of `ix`, moved to the new table.
fn clone_keys(
    b: &Binder,
    rel: &Relation,
    ix: &Index,
    scope: &[(String, TypeId)],
) -> Result<(Vec<IndexKeySpec>, Option<StoredExpr>)> {
    let n_key = usize::from(ix.n_key_columns).min(ix.keys.len());
    let whole_row = || format!("Index \"{}\" contains a whole-row table reference.", ix.name);
    let mut keys = Vec::with_capacity(n_key);
    for k in &ix.keys[..n_key] {
        let column = k.column.and_then(|a| rel.column(a)).map(|c| c.name.clone());
        let expr = match &k.expr {
            Some(e) => {
                reject_whole_row(e, rel, whole_row)?;
                Some(move_index_expr(b, e, rel, scope)?)
            }
            None => None,
        };
        keys.push(IndexKeySpec {
            expr_func_name: column.is_none().then(|| k.name.clone()),
            expr_type: column.is_none().then_some(k.type_id),
            column,
            expr,
            opclass: Some(k.opclass),
            opclass_options: k.opclass_options.clone(),
            collation: (k.collation != 0).then_some(k.collation),
            expr_collation: k.expr_collation,
            descending: k.descending,
            sort_written: false,
            // The default placement (NULLS LAST for ASC, NULLS FIRST for DESC) is left unwritten, as
            // `CREATE INDEX` does, so an access method without that option (GiST) still accepts it.
            nulls_first: (k.nulls_first != k.descending).then_some(k.nulls_first),
        });
    }
    let predicate = match &ix.predicate {
        Some(p) => {
            reject_whole_row(p, rel, whole_row)?;
            Some(move_index_expr(b, p, rel, scope)?)
        }
        None => None,
    };
    Ok((keys, predicate))
}

/// The stand-alone composite type of `OF type`: its OID and columns.
pub(super) fn open_of_type(b: &mut Binder, name: &ObjectName, pos: u32) -> Result<(Oid, Vec<ColumnSpec>)> {
    let ty = types::resolve_data_type(b, &DataType::Custom(name.clone(), Vec::new()), Some(pos))?.id;
    let env = b.env;
    let rel = env.snapshot().user_relations().find(|r| r.rowtype != 0 && r.rowtype == ty.oid);
    let Some(rel) = rel else {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("type {} is not a composite type", b.type_name(ty)),
        ));
    };
    if rel.kind != RelKind::CompositeType {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("type {} is the row type of another table", b.type_name(ty)),
        )
        .with_detail("A typed table must use a stand-alone composite type created with CREATE TYPE."));
    }
    let columns = rel
        .visible_columns()
        .map(|c| {
            let mut spec = ColumnSpec::new(c.name.clone(), c.type_id);
            spec.collation = (c.collation != 0).then_some(c.collation);
            spec.ndims = c.ndims;
            spec
        })
        .collect();
    Ok((ty.oid, columns))
}
