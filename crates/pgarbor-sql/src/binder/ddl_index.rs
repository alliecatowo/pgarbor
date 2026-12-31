//! CREATE INDEX (SQL-32). PG references: `indexcmds.c` (`DefineIndex`, `ComputeIndexAttrs`,
//! `ResolveOpClass`, `CheckPredicate`), `parse_utilcmd.c` (`transformIndexStmt`), `gram.y`
//! (`IndexStmt`, `index_elem`).
//!
//! `bind_create_index(b, ci)` -> `BoundStatement::CreateIndex(Box<IndexSpec>)` (sqlparser `CreateIndex {
//! name, table_name, using, columns: Vec<IndexColumn>, unique, concurrently, if_not_exists, include,
//! nulls_distinct, with, predicate, index_options, alter_options }`):
//! * Table: `env.resolve_relation` (42P01); must be a table or materialized view (42809 `"v" is not a
//!   table or materialized view`); system catalog: 42501 `permission denied: "pg_class" is a system
//!   catalog`.
//! * Name: optional; `None` -> `IndexSpec.name = None` (catalog generates `<table>_<cols>_idx`). Index
//!   lives in the TABLE's schema. A qualified index name is a GRAMMAR error in PG (oracle):
//!   `create index public.zi on t(b)` -> 42601 `syntax error at or near "."` (position of the dot).
//! * Method (`USING`): `btree` (default), `hash`, `gist`, `gin`, `brin`, `spgist`; unknown -> 42704
//!   `access method "foo" does not exist`. What a method cannot do (UNIQUE, INCLUDE, several key
//!   columns, ASC/DESC, NULLS FIRST/LAST) is 0A000 with PG's wording (`pgarbor_catalog::index_am`).
//! * Keys (`IndexColumn { column: OrderByExpr, operator_class }`): a bare column name -> `column:
//!   Some(name)` (42703 `column "x" does not exist`); anything else is an expression key: bind in the
//!   table scope with `ExprCtx::index_expr()` (functions must be IMMUTABLE: 42P17 `functions in index
//!   expression must be marked IMMUTABLE`; no aggregates/windows/sub-selects/SRFs), store with
//!   `stored::store_expr` (canonical text like `lower(name)`), `expr_type` = result type,
//!   `expr_func_name` = the name the written expression suggests (drives the attribute name). `COLLATE`,
//!   operator class (`name_ops` — resolved by name among the builtin opclasses of the method:
//!   `text_pattern_ops`, `int4_ops`, `jsonb_path_ops`...; unknown 42704 `operator class "x" does not
//!   exist for access method "btree"`), `ASC|DESC`, `NULLS FIRST|LAST` (explicit only).
//!   More than 32 key columns: 54011 `cannot use more than 32 columns in an index`.
//! * `INCLUDE (cols)`, `NULLS [NOT] DISTINCT` (`nulls_not_distinct`), `WHERE predicate` (boolean,
//!   immutable functions only: 42P17 `functions in index predicate must be marked IMMUTABLE`; column refs
//!   of the table; stored canonical text), `WITH (opt=value)` -> `options` (names and values are
//!   checked by the catalog, per method), `CONCURRENTLY` -> `concurrently`,
//!   `IF NOT EXISTS`, `UNIQUE`, `ON ONLY`, `TABLESPACE` (carried by `parser::TABLESPACE_MARKER`).
//! * Duplicate index definitions are allowed (PG warns nothing).
use pgarbor_catalog::builtin;
use pgarbor_catalog::ddl::spec::{IndexKeySpec, IndexSpec};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::errors as catalog_errors;
use pgarbor_catalog::ext::opclass_does_not_exist;
use pgarbor_catalog::index_am;
use pgarbor_catalog::model::index::IndexMethod;
use pgarbor_catalog::{CatalogEnv, Column, RelKind, Relation, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{
    BinaryOperator, CreateIndex, Expr, Ident, IndexColumn, IndexOption, IndexType, ObjectName, ObjectNamePart,
    OrderByExpr, OrderBySort, Value, ValueWithSpan,
};
use sqlparser::tokenizer::{Span, Token};

use super::inline_volatility::inlined_volatility;
use super::context::{Binder, ExprCtx};
use super::stored;
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, BoundStatement, ExprKind};
use crate::names::QualName;

/// PG DefineIndex: a relation of a kind that takes no index is "cannot create index on relation".
fn kind_error(name: &str, kind: RelKind) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot create index on relation \"{name}\""))
        .with_detail(super::merge::relkind_detail(kind))
}

/// First OID of user objects (PG `FirstNormalObjectId`); lower OIDs are builtin/system objects.
const FIRST_NORMAL_OID: Oid = 16384;

/// Bind CREATE INDEX (module docs).
pub fn bind_create_index(b: &mut Binder, ci: &CreateIndex) -> Result<BoundStatement> {
    let mut ci = ci.clone();
    let tablespace = b.table_layout.as_ref().and_then(|l| {
        let pos = ci.table_name.0.iter().position(|p| {
            p.as_ident()
                .is_some_and(|id| matches!(l.syntax_marker(id.span), Some(crate::table_layout::SyntaxMarker::Tablespace(_))))
        })?;
        let part = ci.table_name.0.remove(pos);
        match l.syntax_marker(part.as_ident()?.span) {
            Some(crate::table_layout::SyntaxMarker::Tablespace(name)) => Some(name.clone()),
            _ => None,
        }
    });
    let mut spec = bind_index(b, &ci)?;
    spec.tablespace = tablespace;
    Ok(BoundStatement::CreateIndex(Box::new(spec)))
}

fn bind_index(b: &mut Binder, ci: &CreateIndex) -> Result<IndexSpec> {
    if ci.r#async {
        return Err(unsupported("CREATE INDEX ASYNC", None));
    }
    if let Some(opt) = ci.index_options.first() {
        // Index options written after the column list are MySQL syntax; PG rejects them as grammar errors.
        let token = match opt {
            IndexOption::Using(_) => "USING",
            IndexOption::Comment(_) => "COMMENT",
        };
        return Err(diag::syntax_error_near(token, None));
    }
    if !ci.alter_options.is_empty() {
        // MySQL-only `ALGORITHM` / `LOCK` clauses: not PG grammar. The AST carries no span for them.
        return Err(diag::syntax("syntax error", None));
    }
    if ci.columns.is_empty() {
        return Err(diag::invalid_object_definition("must specify at least one column", None));
    }
    if ci.columns.len() + ci.include.len() > 32 {
        return Err(catalog_errors::too_many_index_columns());
    }
    let name = match &ci.name {
        Some(n) => Some(index_name(b, n)?),
        None => None,
    };
    let rel = resolve_table(b, &ci.table_name)?;
    let am = index_method(b, ci.using.as_ref(), ci)?;

    // Expression keys, the predicate and INCLUDE names are bound in a synthetic scope over the table's
    // columns. The scope is removed again whatever happens.
    let depth = b.scopes.len();
    let result = bind_parts(b, rel, ci, name, am);
    b.scopes.truncate(depth);
    result
}

/// Keys, INCLUDE, predicate and options, with the table scope already open.
fn bind_parts(b: &mut Binder, rel: &Relation, ci: &CreateIndex, name: Option<String>, am: IndexAm) -> Result<IndexSpec> {
    // Dropped columns keep their attnum position as placeholder names that users cannot write, so
    // column references bind to the same attnums as the live table.
    let columns: Vec<(String, TypeId)> = rel
        .columns
        .iter()
        .map(|c| {
            let n = if c.is_visible() { c.name.clone() } else { Column::dropped_name(c.attnum) };
            (n, c.type_id)
        })
        .collect();
    let schema = b.env.snapshot().namespace(rel.namespace).map(|n| n.name.clone());
    stored::table_row_scope_in(b, schema.as_deref(), &rel.name, &columns, Some(TypeId::of(rel.rowtype)))?;

    let mut keys = Vec::with_capacity(ci.columns.len());
    for ic in &ci.columns {
        keys.push(bind_key(b, rel, ic, am)?);
    }
    // The operator class options the parser took out of the key list (`parser::IndexOpclassOpts`).
    for o in &b.index_opclass_opts {
        let Some(key) = keys.get_mut(o.key) else {
            return Err(PgError::internal("operator class options name a key that the index does not have"));
        };
        key.opclass_options = o.options.clone();
    }
    let include = bind_include(b, rel, &ci.include)?;
    let predicate = match &ci.predicate {
        Some(e) => Some(bind_predicate(b, rel, e)?),
        None => None,
    };
    let options = bind_with(b, &ci.with)?;

    Ok(IndexSpec {
        table: rel.oid,
        name,
        unique: ci.unique,
        // `NULLS NOT DISTINCT` is parsed as `nulls_distinct = Some(false)`.
        nulls_not_distinct: ci.nulls_distinct == Some(false),
        method: am.method,
        user_am: am.user_am,
        keys,
        include,
        predicate,
        options,
        tablespace: None,
        if_not_exists: ci.if_not_exists,
        concurrently: ci.concurrently,
        only: crate::names::is_only_marked(&ci.table_name, b.table_layout.as_ref()),
    })
}

/// Index name: unqualified (PG `index_elem` grammar; a qualifier is a syntax error at the first dot).
fn index_name(b: &mut Binder, n: &ObjectName) -> Result<String> {
    if n.0.len() != 1 {
        let pos = match n.0.first() {
            Some(ObjectNamePart::Identifier(id)) => dot_position(b, id),
            _ => None,
        };
        return Err(diag::syntax_error_near(".", pos));
    }
    match &n.0[0] {
        ObjectNamePart::Identifier(id) => Ok(b.ident(id)),
        ObjectNamePart::Function(_) => Err(diag::syntax("syntax error", None)),
    }
}

/// Position of the `.` that follows identifier `id` (written without spaces, as PG reports it).
pub(super) fn dot_position(b: &Binder, id: &Ident) -> Option<u32> {
    // The identifier span ends just past its last character; the first significant token after it
    // is the dot (blanks and comments may sit between the two), and PG reports that token's position.
    let end = id.span.end;
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    let toks = sqlparser::tokenizer::Tokenizer::new(&dialect, b.src.text()).tokenize_with_location().ok()?;
    let dot = toks.iter().find(|t| {
        (t.span.start.line, t.span.start.column) >= (end.line, end.column)
            && !matches!(t.token, Token::Whitespace(_))
    })?;
    if dot.token != Token::Period {
        return None;
    }
    b.pos_span(Span::new(dot.span.start, dot.span.start))
}

/// Table of the index: 42P01 via the catalog, cross-database names, system catalogs, kind check.
fn resolve_table<'a>(b: &mut Binder<'a>, n: &ObjectName) -> Result<&'a Relation> {
    let qn: QualName = b.qual(n)?;
    if let Some(cat) = &qn.catalog
        && *cat != b.ctx.session.database {
            return Err(diag::cross_database_relation(&format!("{}.{}", cat, qn.display()), qn.pos));
        }
    let env: &'a CatalogEnv = b.env;
    // DefineIndex looks the table up without a parse location: no POSITION field.
    // A sequence or an index is found by name but is not a Relation: DefineIndex refuses it by kind.
    let rel = match env.resolve_class(qn.schema_str(), &qn.name)? {
        ClassRef::Relation(oid) => {
            env.snapshot().relation(oid).ok_or_else(|| catalog_errors::cache_lookup_failed("relation", oid))?
        }
        ClassRef::Sequence(_) => {
            return Err(at(kind_error(&qn.name, RelKind::Sequence), qn.pos));
        }
        ClassRef::Index(_) => return Err(at(kind_error(&qn.name, RelKind::Index), qn.pos)),
        ClassRef::SystemIndex(_) => env.resolve_relation(qn.schema_str(), &qn.name)?,
    };
    // PG DefineIndex: `IsSystemRelation` is the catalog OID range or a TOAST relation. A user table moved into
    // pg_catalog keeps its normal OID and stays indexable.
    if rel.oid < FIRST_NORMAL_OID || rel.namespace == builtin::PG_TOAST_NAMESPACE {
        return Err(at(catalog_errors::system_catalog_permission(&rel.name), qn.pos));
    }
    // PG DefineIndex: only these kinds take an index; any other kind is "cannot create index on relation".
    if !matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
        return Err(kind_error(&rel.name, rel.kind));
    }
    Ok(rel)
}

/// Access method from `USING` (module docs). DefineIndex checks the capabilities of the method before
/// anything is built.
fn index_method(b: &mut Binder, using: Option<&IndexType>, ci: &CreateIndex) -> Result<IndexAm> {
    let name: String = match using {
        None | Some(IndexType::BTree) => "btree".to_string(),
        Some(IndexType::Hash) => "hash".to_string(),
        Some(IndexType::GIN) => "gin".to_string(),
        Some(IndexType::GiST) => "gist".to_string(),
        Some(IndexType::SPGiST) => "spgist".to_string(),
        Some(IndexType::BRIN) => "brin".to_string(),
        Some(IndexType::Bloom) => "bloom".to_string(),
        Some(IndexType::Custom(id)) => b.ident(id),
    };
    // PG `DefineIndex`: the obsolete name `rtree` stands for `gist` unless an access method has it.
    let name = if name == "rtree" && b.env.access_method_oid(&name).is_none() {
        b.notice(PgError::notice("substituting access method \"gist\" for obsolete method \"rtree\""));
        "gist".to_string()
    } else {
        name
    };
    let am = IndexAm::named(b, &name)?;
    let method = am.method;
    if ci.unique && !method.can_unique() {
        return Err(index_am::unsupported(&name, "unique indexes"));
    }
    if !ci.include.is_empty() && !method.can_include() {
        return Err(index_am::unsupported(&name, "included columns"));
    }
    if ci.columns.len() > 1 && !method.can_multicol() {
        return Err(index_am::unsupported(&name, "multicolumn indexes"));
    }
    Ok(am)
}

/// The access method of a new index: what it does, and which `pg_am` row names it.
#[derive(Clone, Copy)]
pub(crate) struct IndexAm {
    pub method: IndexMethod,
    /// OID of a user access method, 0 for a builtin one.
    pub user_am: Oid,
}

impl IndexAm {
    pub(crate) const BTREE: IndexAm = IndexAm::builtin(IndexMethod::Btree);

    pub(crate) const fn builtin(method: IndexMethod) -> IndexAm {
        IndexAm { method, user_am: 0 }
    }

    /// The index access method called `name` (folded). A table access method is 42809, as in
    /// PG `GetIndexAmRoutineByAmId`.
    pub(crate) fn named(b: &Binder, name: &str) -> Result<IndexAm> {
        if let Some(method) = IndexMethod::from_name(name) {
            return Ok(IndexAm { method, user_am: 0 });
        }
        let env: &CatalogEnv = b.env;
        let oid = env.access_method_oid(name).ok_or_else(|| catalog_errors::access_method_does_not_exist(name))?;
        let user = env.snapshot().user_access_method_by_name(name);
        if user.is_none_or(|a| !a.index) {
            let msg = format!("access method \"{name}\" is not of type INDEX");
            return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, msg));
        }
        let method = index_am::method_of(env, oid)
            .ok_or_else(|| PgError::unimplemented("CAT-13", format!("the handler of access method \"{name}\"")))?;
        Ok(IndexAm { method, user_am: oid })
    }

    pub(crate) fn oid(self) -> Oid {
        if self.user_am != 0 { self.user_am } else { self.method.am_oid() }
    }

    fn name(self, b: &Binder) -> String {
        b.env.access_method_display_name(self.oid()).unwrap_or_default()
    }
}

/// One key column (module docs): a bare column name or an expression, with opclass, COLLATE and order.
pub(crate) fn resolve_table_opclass(b: &mut Binder, n: &ObjectName, key_type: Oid, am: IndexAm) -> Result<Oid> {
    resolve_opclass(b, n, Some(key_type), am)
}

fn bind_key(b: &mut Binder, rel: &Relation, ic: &IndexColumn, am: IndexAm) -> Result<IndexKeySpec> {
    let (descending, nulls_first) = sort_options(b, &ic.column)?;
    let sort_written = ic.column.options.sort.is_some();
    let (base, collation) = match &ic.column.expr {
        Expr::Collate { expr, collation } => (&**expr, Some(collation)),
        other => (other, None),
    };

    if let Expr::Identifier(id) = base {
        let name = b.ident(id);
        let col = rel.column_by_name(&name);
        if col.is_none() && !is_system_column(&name) {
            return Err(diag::undefined_column(None, &name, None));
        }
        if col.is_none() {
            return Err(system_column_index_error());
        }
        let key_type: Option<Oid> = col.map(|c| c.type_id.oid);
        let collation_oid = match collation {
            Some(c) => Some(resolve_collation(b, c, am.method)?),
            None => None,
        };
        let opclass = match &ic.operator_class {
            Some(n) => Some(resolve_opclass(b, n, key_type, am)?),
            None => None,
        };
            return Ok(IndexKeySpec {
            column: Some(name),
            expr: None,
            expr_func_name: None,
            expr_type: None,
            opclass,
            opclass_options: Vec::new(),
            collation: collation_oid,
            expr_collation: 0,
            descending,
            sort_written,
            nulls_first,
        });
    }

    let names = |a: i16| column_name_for_attnum(rel, a);
    let mut refs: Vec<i16> = Vec::new();
    if let Expr::Subquery(_) = base {
        // PG's index_elem takes an a_expr, which cannot start with a sub-select: the key is a syntax
        // error at the query's first keyword.
        let (word, at) = subquery_key_keyword(b, base);
        return Err(diag::syntax_error_near(&word, at));
    }
    reject_system_expr(b, base, ExprCtx::index_expr())?;
    let (mut bound, mut stored_expr) =
        stored::bind_ddl_expr(b, base, ExprCtx::index_expr(), None, Some(rel.oid), &mut refs, &names)?;
    ensure_immutable(b, &bound, "index expression")?;
    let mut key_collation = match collation {
        Some(c) => Some(resolve_collation(b, c, am.method)?),
        None => None,
    };
    // PG `ComputeIndexAttrs` takes the COLLATE clauses off: `((x COLLATE y))` is the key `x COLLATE y`.
    let mut inner = base;
    while let ExprKind::Collate(c) = bound.kind {
        key_collation = key_collation.or(Some(c.collation));
        bound = c.arg;
        while let Expr::Nested(e) = inner {
            inner = e;
        }
        let Expr::Collate { expr, .. } = inner else {
            return Err(PgError::internal("a COLLATE clause without its syntax"));
        };
        inner = expr;
        while let Expr::Nested(e) = inner {
            inner = e;
        }
        if !matches!(inner, Expr::Collate { .. }) {
            refs.clear();
            stored_expr =
                stored::bind_ddl_expr(b, inner, ExprCtx::index_expr(), None, Some(rel.oid), &mut refs, &names)?.1;
        }
    }
    // PG `ComputeIndexAttrs`: an expression key takes the collation its expression derives.
    let expr_collation = super::collation::assign_over_relation(b, rel.oid, &mut bound)?;
    let derived = Some(expr_collation).filter(|c| *c != 0 && *c != oids::INDETERMINATE_COLLATION);
    if let Some(c) = key_collation.or(derived) {
        check_key_collation(b, c, am.method, None)?;
    }
    if let ExprKind::Column(c) = &bound.kind
        && let Some(name) = column_name_for_attnum(rel, c.attnum).filter(|_| c.levels_up == 0) {
            let opclass = match &ic.operator_class {
                Some(n) => Some(resolve_opclass(b, n, Some(bound.ty.oid), am)?),
                None => None,
            };
            return Ok(IndexKeySpec {
                column: Some(name),
                expr: None,
                expr_func_name: None,
                expr_type: None,
                opclass,
                opclass_options: Vec::new(),
                // A column written as an expression follows the column, like any other column key.
                collation: key_collation,
                expr_collation: 0,
                descending,
                sort_written,
                nulls_first,
            });
        }

    let func_name = super::target::figure_index_colname(b, base)?;
    let expr_type = bound.ty;
    let opclass = match &ic.operator_class {
        Some(n) => Some(resolve_opclass(b, n, Some(expr_type.oid), am)?),
        None => None,
    };
    if key_collation.is_none() && expr_collation == oids::INDETERMINATE_COLLATION {
        let message = "could not determine which collation to use for index expression";
        return Err(PgError::new(SqlState::INDETERMINATE_COLLATION, message)
            .with_hint("Use the COLLATE clause to set the collation explicitly."));
    }
    let key_collation = key_collation.or(derived);
    Ok(IndexKeySpec {
        column: None,
        expr: Some(stored_expr),
        expr_func_name: func_name,
        expr_type: Some(expr_type),
        opclass,
        opclass_options: Vec::new(),
        collation: key_collation,
        expr_collation,
        descending,
        sort_written,
        nulls_first,
    })
}

/// `ASC|DESC` and explicit `NULLS FIRST|LAST`. `USING <operator>` ordering is not supported.
fn sort_options(b: &Binder, oe: &OrderByExpr) -> Result<(bool, Option<bool>)> {
    let descending = match &oe.options.sort {
        None | Some(OrderBySort::Asc) => false,
        Some(OrderBySort::Desc) => true,
        Some(OrderBySort::Using(_)) => {
            return Err(unsupported("index column ordering with USING operator", b.pos(&oe.expr)));
        }
    };
    Ok((descending, oe.options.nulls_first))
}

/// `COLLATE name` -> collation OID (42704 `collation "x" for encoding "UTF8" does not exist` via the catalog).
pub(super) fn resolve_collation(b: &mut Binder, n: &ObjectName, method: IndexMethod) -> Result<Oid> {
    let qn: QualName = b.qual(n)?;
    // A key column's COLLATE is looked up by ComputeIndexAttrs without a parse state, so an unknown
    // collation carries no position (only the expression form `(x COLLATE c)` is parsed in context).
    let oid = b.env.collation_oid(qn.schema_str(), &qn.name)?;
    check_key_collation(b, oid, method, qn.pos)?;
    Ok(oid)
}

/// Only btree entries are written under the collation of their key.
pub(super) fn check_key_collation(b: &Binder, collation: Oid, method: IndexMethod, pos: Option<u32>) -> Result<()> {
    if method != IndexMethod::Btree && b.env.collation_info(collation).is_some_and(|c| !c.deterministic) {
        let what = "indexes other than btree with a nondeterministic collation";
        return Err(at(PgError::unimplemented("SQL-32", what), pos));
    }
    Ok(())
}

/// Operator class of `am` by name (PG `ResolveOpClass`). `key_type` (when known) must be
/// binary-coercible to the opclass input type (PG 42804 `operator class "x" does not accept data
/// type y`).
fn resolve_opclass(b: &mut Binder, n: &ObjectName, key_type: Option<Oid>, am: IndexAm) -> Result<Oid> {
    let qn: QualName = b.qual(n)?;
    let env: &CatalogEnv = b.env;
    // PG raises these without parser_errposition: no POSITION field.
    let oid = env
        .lookup_opclass(am.oid(), qn.schema_str(), &qn.name)?
        .ok_or_else(|| opclass_does_not_exist(&qn.display(), &am.name(b)))?;
    let input = index_am::opclass_input_type(env, oid).ok_or_else(|| PgError::internal(format!("cache lookup failed for opclass {oid}")))?;
    check_opclass_type(b, &qn, key_type, input)?;
    Ok(oid)
}

fn check_opclass_type(b: &mut Binder, qn: &QualName, key_type: Option<Oid>, input_type: Oid) -> Result<()> {
    if let Some(kt) = key_type {
        let env: &dyn TypeEnv = b.env;
        if !is_binary_coercible(env, kt, input_type)? {
            let msg = format!("operator class \"{}\" does not accept data type {}", qn.display(), b.type_name(TypeId::of(kt)));
            return Err(PgError::new(SqlState::DATATYPE_MISMATCH, msg));
        }
    }
    Ok(())
}

/// INCLUDE columns: plain existing columns (42703 otherwise).
fn bind_include(b: &mut Binder, rel: &Relation, names: &[Ident]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(names.len());
    for id in names {
        let name = b.ident(id);
        if rel.column_by_name(&name).is_none() {
            if !is_system_column(&name) {
                return Err(diag::undefined_column(None, &name, None));
            }
            return Err(system_column_index_error());
        }
        out.push(name);
    }
    Ok(out)
}

/// `WHERE` predicate: boolean, immutable, stored as canonical text.
fn bind_predicate(b: &mut Binder, rel: &Relation, e: &Expr) -> Result<StoredExpr> {
    let ec = ExprCtx { clause: ExprClause::IndexPredicate, ..ExprCtx::index_expr() };
    let names = |a: i16| column_name_for_attnum(rel, a);
    let mut refs: Vec<i16> = Vec::new();
    reject_system_expr(b, e, ec)?;
    let (bound, stored_expr) = stored::bind_ddl_expr(b, e, ec, None, Some(rel.oid), &mut refs, &names)?;
    if bound.ty.oid != oids::BOOL {
        let actual = b.type_name(bound.ty);
        return Err(diag::not_boolean("WHERE", &actual, b.pos(e)));
    }
    ensure_immutable(b, &bound, "index predicate")?;
    Ok(stored_expr)
}

/// `WITH (name = value, ...)` -> `name=value` strings. The access method (`index_am`) checks names and values.
fn bind_with(b: &mut Binder, with: &[Expr]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(with.len());
    for e in with {
        let pos = b.pos(e);
        let (id, value) = match e {
            Expr::BinaryOp { left, op: BinaryOperator::Eq, right } => match &**left {
                Expr::Identifier(id) => (id, value_text(b, right, pos)?),
                _ => return Err(diag::syntax("syntax error", pos)),
            },
            // `WITH (name)` is the boolean `true` (PG `defGetString` of a bare option).
            Expr::Identifier(id) => (id, "true".to_string()),
            _ => return Err(diag::syntax("syntax error", pos)),
        };
        out.push(format!("{}={value}", b.ident(id)));
    }
    Ok(out)
}

/// Literal text of a `WITH` option value (numbers, strings, booleans, bare words).
fn value_text(b: &mut Binder, e: &Expr, pos: Option<u32>) -> Result<String> {
    match e {
        Expr::Value(ValueWithSpan { value, .. }) => match value {
            Value::Number(n, _) => Ok(n.clone()),
            Value::SingleQuotedString(s) => Ok(s.clone()),
            Value::Boolean(v) => Ok(if *v { "true".to_string() } else { "false".to_string() }),
            _ => Err(diag::syntax("syntax error", pos)),
        },
        Expr::Identifier(id) => Ok(b.ident(id)),
        _ => Err(diag::syntax("syntax error", pos)),
    }
}

/// Immutability of an index expression or predicate (42P17). `what` is `index expression` or
/// `index predicate`.
pub(super) fn ensure_immutable(b: &mut Binder, bound: &BoundExpr, what: &str) -> Result<()> {
    if inlined_volatility(b, bound)? == Volatility::Immutable {
        return Ok(());
    }
    Err(diag::invalid_object_definition(format!("functions in {what} must be marked IMMUTABLE"), None))
}

/// Column name of attnum `a` for stored-expression deparsing (dropped columns have no name).
fn column_name_for_attnum(rel: &Relation, a: i16) -> Option<String> {
    rel.column(a).filter(|c| c.is_visible()).map(|c| c.name.clone())
}

/// System column names that the catalog resolves (its own 42704 applies to them).
/// indexcmds.c `DefineIndex`: system attributes (attnum < 0) cannot be index keys, INCLUDE columns or
/// referenced by index expressions and predicates.
fn system_column_index_error() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "index creation on system columns is not supported")
}

/// The first keyword of a parenthesized sub-select used as an index key, and its 1-based position
/// (the `(` that wraps the query is skipped). Position is `None` when the span is unknown.
fn subquery_key_keyword(b: &Binder, e: &Expr) -> (String, Option<u32>) {
    let Some(start) = b.pos(e) else { return ("SELECT".to_string(), None) };
    let chars: Vec<char> = b.src.text().chars().collect();
    let mut i = (start as usize).saturating_sub(1);
    while chars.get(i).is_some_and(|c| *c == '(' || c.is_whitespace()) {
        i += 1;
    }
    let word: String = chars[i.min(chars.len())..].iter().take_while(|c| c.is_ascii_alphabetic()).collect();
    (word, Some(i as u32 + 1))
}

pub(super) fn reject_system_expr(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<()> {
    // Reject before storing/deparsing; the stored-expression namer only accepts user attributes. A system
    // column the expression binder does not read yet (0A000 "not supported by PGArbor yet") is the same
    // DefineIndex error PG gives for it, so it is replaced rather than passed through.
    let bound = super::expr::bind_expr(b, e, ec).map_err(|err| {
        let unread_system_column = err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED
            && err.message.starts_with("system column \"")
            && err.message.ends_with("\" is not supported by PGArbor yet");
        if unread_system_column { system_column_index_error() } else { err }
    })?;
    if bound.any(&mut |n| matches!(&n.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum < 0)) {
        return Err(system_column_index_error());
    }
    Ok(())
}

fn is_system_column(name: &str) -> bool {
    matches!(name, "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid")
}

fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    e.position = pos;
    e
}

/// 0A000 `<what> is not supported by PGArbor yet`.
fn unsupported(what: &str, pos: Option<u32>) -> PgError {
    at(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} is not supported by PGArbor yet")), pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn parse_index(sql: &str) -> CreateIndex {
        let stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL parses");
        match stmts.into_iter().next() {
            Some(sqlparser::ast::Statement::CreateIndex(ci)) => ci,
            other => panic!("expected CREATE INDEX in test input, got {other:?}"),
        }
    }

    #[test]
    fn system_column_names() {
        assert!(is_system_column("xmin"));
        assert!(is_system_column("ctid"));
        assert!(!is_system_column("a"));
    }

    #[test]
    fn bare_subquery_key_is_a_subquery_node() {
        // The parenthesized key `((SELECT 1))` must reach the binder as a sub-select so the syntax
        // error check in `bind_key` applies.
        let ci = parse_index("CREATE INDEX t_bad ON t ((SELECT 1))");
        assert!(matches!(&ci.columns[0].column.expr, Expr::Subquery(_)));
    }

    #[test]
    fn parsed_shapes_for_binder_inputs() {
        let ci = parse_index("CREATE INDEX ON t(a)");
        assert!(ci.name.is_none());
        assert_eq!(ci.columns.len(), 1);
        assert!(ci.predicate.is_none());

        let ci = parse_index("CREATE UNIQUE INDEX i ON t(lower(b)) WHERE a > 0");
        assert!(ci.unique);
        assert_eq!(ci.columns.len(), 1);
        assert!(ci.predicate.is_some());

        let ci = parse_index("CREATE INDEX i ON t(a) WITH (fillfactor = 70)");
        assert_eq!(ci.with.len(), 1);
    }

    #[test]
    fn qualified_index_name_is_parsed_as_multi_part_name() {
        // The binder turns the multi-part name into a 42601 at the first dot; the AST keeps the parts.
        let ci = parse_index("CREATE INDEX public.zi ON t(b)");
        assert_eq!(ci.name.as_ref().map(|n| n.0.len()), Some(2));
    }

    #[test]
    fn expression_key_binding_needs_stored_expr() {
        // Expression keys go through stored::bind_ddl_expr (SQL-29), which is not implemented yet.
    }
}
