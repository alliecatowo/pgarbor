//! `CREATE TABLE ... (LIKE source [INCLUDING|EXCLUDING option]...)` (PG `parse_utilcmd.c`
//! `transformTableLikeClause` / `expandTableLikeClause`).
//!
//! The parser leaves each clause as a marker column entry ([`LIKE_MARKER`]); it is expanded here, in
//! place, into the source's columns and constraints. What can only be attached to an existing table
//! (indexes that back no constraint, comments) travels in [`LikeExtras`].

use std::borrow::Cow;

use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, ConstraintSpecKind, GeneratedSpec, IdentitySpec, IndexKeySpec, IndexSpec,
    LikeCommentTarget, LikeExtras, LikeIndex, SeqBound, SequenceOptions, SELF_REL,
};
use pgarbor_catalog::model::common::{ObjClass, ObjectAddress, StoredExpr};
use pgarbor_catalog::model::constraint::ConstraintKind;
use pgarbor_catalog::model::relation::Relation;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::CatalogTxn;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{ColumnDef, ColumnOption, CreateTable, DataType, Ident};

use super::Binder;
use crate::diag;
use crate::parser::LIKE_MARKER;

// Bits of the marker's option mask, in PG's option order.
const COMMENTS: u16 = 1;
const COMPRESSION: u16 = 1 << 1;
const CONSTRAINTS: u16 = 1 << 2;
const DEFAULTS: u16 = 1 << 3;
const GENERATED: u16 = 1 << 4;
const IDENTITY: u16 = 1 << 5;
const INDEXES: u16 = 1 << 6;
// STATISTICS (1 << 7) copies extended statistics objects, of which there are none: CREATE STATISTICS
// is not supported.
const STORAGE: u16 = 1 << 8;

/// A CREATE TABLE with its LIKE clauses expanded.
pub(super) struct Expanded<'c> {
    /// The statement with one option-less column entry per copied column, so that entries stay
    /// aligned with `columns`.
    pub stmt: Cow<'c, CreateTable>,
    pub columns: Vec<ColumnSpec>,
    pub constraints: Vec<ConstraintSpec>,
    pub extras: LikeExtras,
}

/// The option mask of a marker entry.
fn marker_mask(def: &ColumnDef) -> Option<u16> {
    def.name.value.strip_prefix(LIKE_MARKER)?.parse().ok()
}

/// Binds the column list, expanding LIKE entries; `bind_local` binds an ordinary entry.
pub(super) fn expand<'c>(
    b: &mut Binder,
    ct: &'c CreateTable,
    skip: bool,
    mut bind_local: impl FnMut(&mut Binder, &ColumnDef) -> Result<ColumnSpec>,
) -> Result<Expanded<'c>> {
    let mut out = Expanded { stmt: Cow::Borrowed(ct), columns: Vec::new(), constraints: Vec::new(), extras: LikeExtras::default() };
    let has_like = ct.columns.iter().any(|d| marker_mask(d).is_some());
    // `IF NOT EXISTS` on an existing relation: PG looks no further.
    if has_like && skip {
        let stmt = out.stmt.to_mut();
        stmt.columns.clear();
        stmt.constraints.clear();
        return Ok(out);
    }
    let mut defs = Vec::new();
    for def in &ct.columns {
        let first = out.columns.len();
        match marker_mask(def) {
            Some(mask) => {
                copy_source(b, def, mask, &mut out)?;
                defs.extend(out.columns[first..].iter().map(|c| ColumnDef {
                    name: Ident::with_quote('"', c.name.clone()),
                    data_type: DataType::Int(None),
                    options: Vec::new(),
                }));
            }
            None => {
                let column = bind_local(b, def)?;
                out.columns.push(column);
                defs.push(def.clone());
            }
        }
        for i in first..out.columns.len() {
            let name = &out.columns[i].name;
            if out.columns[..i].iter().any(|c| &c.name == name) {
                return Err(PgError::new(SqlState::DUPLICATE_COLUMN, format!("column \"{name}\" specified more than once")));
            }
        }
    }
    if has_like {
        out.stmt.to_mut().columns = defs;
    }
    Ok(out)
}

fn invalid_source(name: &str, plural: &str) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("relation \"{name}\" is invalid in LIKE clause"))
        .with_detail(format!("This operation is not supported for {plural}."))
}

/// `expr` of the source relation, moved onto the new table: column dependencies follow `map`
/// (source attnum to new attnum).
fn moved(expr: &StoredExpr, source: &Relation, map: &[(i16, i16)]) -> StoredExpr {
    let mut e = expr.clone();
    for d in e.depends_on.iter_mut().filter(|d| d.class == ObjClass::Relation && d.oid == source.oid) {
        d.oid = SELF_REL;
        if let Some((_, new)) = map.iter().find(|(old, _)| i32::from(*old) == d.sub_id) {
            d.sub_id = i32::from(*new);
        }
    }
    e.bound = None;
    e
}

fn copy_source(b: &mut Binder, def: &ColumnDef, mask: u16, out: &mut Expanded) -> Result<()> {
    let Some(name) = def.options.iter().find_map(|o| match &o.option {
        ColumnOption::ForeignKey(fk) => Some(&fk.foreign_table),
        _ => None,
    }) else {
        return Err(PgError::internal("LIKE marker without a source relation"));
    };
    let env = b.env;
    let qn = b.qual(name)?;
    // PG opens the source whatever its kind, then rejects the kinds without columns to copy.
    let at = |e: PgError| super::ddl_partition::at(e, qn.pos);
    let rel = match env.resolve_class(qn.schema.as_deref(), &qn.name).map_err(at)? {
        ClassRef::Relation(oid) => {
            env.snapshot().relation(oid).ok_or_else(|| PgError::internal("LIKE source relation is missing"))?
        }
        ClassRef::Sequence(_) => return Err(at(invalid_source(&qn.name, "sequences"))),
        ClassRef::Index(_) | ClassRef::SystemIndex(_) => return Err(at(invalid_source(&qn.name, "indexes"))),
    };
    let snap = env.snapshot();
    let comment = |addr: ObjectAddress| -> Option<String> {
        if mask & COMMENTS == 0 {
            return None;
        }
        snap.description(&CatalogTxn::description_key_for(&addr)?).map(str::to_owned)
    };
    out.extras.sources.push(rel.oid);
    let mut constraints = snap.constraints_of(rel.oid);
    constraints.sort_by_key(|c| c.oid);

    let visible: Vec<_> = rel.columns.iter().filter(|c| !c.dropped).collect();
    // (source attnum, new attnum); the column limit is checked by the caller.
    let map: Vec<(i16, i16)> =
        visible.iter().enumerate().map(|(i, c)| (c.attnum, (out.columns.len() + i + 1) as i16)).collect();
    let column_name = |attnum: i16| -> Result<String> {
        rel.column(attnum).map(|c| c.name.clone()).ok_or_else(|| PgError::internal("LIKE source column is missing"))
    };
    let column_names = |attnums: &[i16]| attnums.iter().map(|a| column_name(*a)).collect::<Result<Vec<_>>>();

    for c in visible {
        let mut column = ColumnSpec::new(c.name.clone(), c.type_id);
        column.ndims = c.ndims;
        column.collation = (c.collation != 0).then_some(c.collation);
        if c.not_null {
            let constraint = constraints.iter().find(|k| k.kind == ConstraintKind::NotNull && k.columns == [c.attnum]);
            if constraint.is_some_and(|k| k.no_inherit) {
                return Err(diag::unsupported_construct("LIKE of a NOT NULL NO INHERIT column", qn.pos));
            }
            column.not_null = Some(constraint.map(|k| k.name.clone()));
            if let Some(text) = constraint.and_then(|k| comment(ObjectAddress::constraint(k.oid))) {
                if let Some(k) = constraint {
                    out.extras.comments.push((LikeCommentTarget::Constraint(k.name.clone()), text));
                }
            }
        }
        if let Some(default) = &c.default {
            match c.generated {
                Some(kind) if mask & GENERATED != 0 => {
                    column.generated = Some(GeneratedSpec { kind, expr: moved(&default.expr, rel, &map) });
                }
                None if mask & DEFAULTS != 0 => column.default = Some(moved(&default.expr, rel, &map)),
                _ => {}
            }
        }
        if let Some(identity) = c.identity.as_ref().filter(|_| mask & IDENTITY != 0) {
            let seq = snap.sequence(identity.sequence).ok_or_else(|| PgError::internal("identity sequence is missing"))?;
            column.identity = Some(IdentitySpec {
                kind: identity.kind,
                options: SequenceOptions {
                    increment: Some(seq.increment),
                    minvalue: Some(SeqBound::Value(seq.min)),
                    maxvalue: Some(SeqBound::Value(seq.max)),
                    start: Some(seq.start),
                    cache: Some(seq.cache),
                    cycle: Some(seq.cycle),
                    ..Default::default()
                },
                sequence_name: None,
            });
        }
        if mask & STORAGE != 0 {
            column.storage = c.storage;
        }
        if mask & COMPRESSION != 0 {
            column.compression = c.compression;
        }
        if let Some(text) = comment(ObjectAddress::column(rel.oid, c.attnum)) {
            out.extras.comments.push((LikeCommentTarget::Column(c.name.clone()), text));
        }
        out.columns.push(column);
    }

    if mask & CONSTRAINTS != 0 {
        for k in constraints.iter().filter(|k| k.kind == ConstraintKind::Check) {
            let Some(expr) = &k.check else { continue };
            let mut spec = ConstraintSpec::new(ConstraintSpecKind::Check {
                expr: moved(expr, rel, &map),
                columns: column_names(&k.columns)?,
                no_inherit: k.no_inherit,
            });
            spec.name = Some(k.name.clone());
            spec.enforced = k.enforced;
            spec.not_valid = !k.enforced;
            out.constraints.push(spec);
            if let Some(text) = comment(ObjectAddress::constraint(k.oid)) {
                out.extras.comments.push((LikeCommentTarget::Constraint(k.name.clone()), text));
            }
        }
    }

    if mask & INDEXES != 0 {
        let mut indexes = snap.indexes_of(rel.oid);
        indexes.sort_by_key(|i| i.oid);
        for index in indexes {
            if index.exclusion {
                return Err(diag::unsupported_construct("LIKE INCLUDING INDEXES of an exclusion constraint", qn.pos));
            }
            let n_keys = usize::from(index.n_key_columns).min(index.keys.len());
            let (keys, included) = index.keys.split_at(n_keys);
            let include = included
                .iter()
                .map(|k| column_name(k.column.unwrap_or(0)))
                .collect::<Result<Vec<_>>>()?;
            let comment = comment(ObjectAddress::relation(index.oid));
            if let Some(k) = index.constraint.and_then(|oid| constraints.iter().find(|k| k.oid == oid)) {
                let columns = column_names(&k.columns)?;
                let primary = k.kind == ConstraintKind::PrimaryKey;
                let mut spec = ConstraintSpec::new(if primary {
                    ConstraintSpecKind::PrimaryKey { columns: columns.clone(), include }
                } else {
                    ConstraintSpecKind::Unique { columns: columns.clone(), include, nulls_not_distinct: index.nulls_not_distinct }
                });
                spec.deferrable = k.deferrable;
                spec.initially_deferred = k.initially_deferred;
                spec.index_options = index.options.clone();
                out.constraints.push(spec);
                if let Some(text) = comment {
                    out.extras.comments.push((LikeCommentTarget::KeyIndex { primary, columns }, text));
                }
                continue;
            }
            let keys = keys
                .iter()
                .map(|k| {
                    Ok(IndexKeySpec {
                        column: k.column.map(column_name).transpose()?,
                        expr: k.expr.as_ref().map(|e| moved(e, rel, &map)),
                        // `lower(x)` names its index attribute `lower`, other expressions `expr[n]`.
                        expr_func_name: (k.expr.is_some() && !k.name.starts_with("expr")).then(|| k.name.clone()),
                        expr_type: k.expr.is_some().then_some(k.type_id),
                        opclass: (k.opclass != 0).then_some(k.opclass),
                        collation: (k.collation != 0).then_some(k.collation),
                        descending: k.descending,
                        nulls_first: Some(k.nulls_first),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            out.extras.indexes.push(LikeIndex {
                spec: IndexSpec {
                    table: SELF_REL,
                    name: None,
                    unique: index.unique,
                    nulls_not_distinct: index.nulls_not_distinct,
                    method: index.method,
                    keys,
                    include,
                    predicate: index.predicate.as_ref().map(|e| moved(e, rel, &map)),
                    options: index.options.clone(),
                    if_not_exists: false,
                    concurrently: false,
                },
                comment,
            });
        }
    }
    Ok(())
}
