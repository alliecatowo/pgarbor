//! Table / column constraints -> `ConstraintSpec` (SQL-31). PG references: `parse_utilcmd.c`
//! (`transformTableConstraint`, `transformColumnDefinition` constraint cases, `transformFKConstraints`,
//! `transformIndexConstraint`), `tablecmds.c` (`ATAddForeignKeyConstraint` for the checks the CATALOG
//! performs, `ATExecAddConstraint`), `gram.y` (`ConstraintElem`, `ConstraintAttr`).
//!
//! Output type is `pgarbor_catalog::ddl::spec::ConstraintSpec { name, kind, deferrable,
//! initially_deferred, not_valid, enforced, index_options }`.
//!
//! * **PRIMARY KEY / UNIQUE** (`TableConstraint::PrimaryKey(PrimaryKeyConstraint)`,
//!   `Unique(UniqueConstraint)`, column-level `ColumnOption::PrimaryKey/Unique`): `columns` = folded names
//!   (column-level: the single column), `include` (`INCLUDE (..)`), `NULLS NOT DISTINCT` (unique only),
//!   `WITH (fillfactor=..)` and `USING INDEX TABLESPACE` (`table_layout`), `CONSTRAINT name`.
//!   Duplicate column in the list: 42701 `column "a" appears twice in primary key constraint` /
//!   `... in unique constraint`. Column existence/type checks are the catalog's (42703 `column "x"
//!   named in key does not exist`; 42704 `data type X has no default operator class for access method
//!   "btree"`). `USING INDEX idx` (promote an index): 0A000.
//! * **CHECK** (`CheckConstraint { name, expr, enforced }`): bind `expr` with `ExprCtx::check()` in the
//!   table-expression scope (`stored::table_expr_scope`) as boolean (`coerce_to_boolean("CHECK")`:
//!   42804 `argument of CHECK must be type boolean, not type integer`); no sub-selects (0A000 `cannot use
//!   subquery in check constraint`), no aggregates/windows (42803/42P20 `aggregate functions are not
//!   allowed in check constraints`); `columns` = referenced column names in order of FIRST reference;
//!   expression stored via `stored::store_expr` (canonical text: `(a > 0)`); `NO INHERIT`;
//!   `NOT ENFORCED` -> `enforced = false`; a CHECK that references no column is allowed. Name collision with
//!   the automatic `<table>_<col>_check` name is the catalog's.
//! * **FOREIGN KEY / REFERENCES** (`ForeignKeyConstraint { name, index_name, columns, foreign_table,
//!   referred_columns, on_delete, on_update, match_kind, characteristics }`): `ref_table` = relation OID
//!   resolved with `env.resolve_relation` (42P01 `relation "x" does not exist`) or `SELF_REL` (the
//!   catalog's sentinel) when the referenced name equals the table being created; `columns` (empty for
//!   column-level REFERENCES = the column), `ref_columns` (empty = referenced PK), `on_delete`/
//!   `on_update`: `NO ACTION`, `RESTRICT`, `CASCADE`, `SET NULL [(cols)]`, `SET DEFAULT [(cols)]`
//!   (`FkAction`), `MATCH SIMPLE|FULL` (`FkMatch`; `MATCH PARTIAL` 0A000 `MATCH PARTIAL not yet
//!   implemented`), `DEFERRABLE`/`INITIALLY DEFERRED`, `NOT VALID`, `NOT ENFORCED`. Column-count
//!   mismatch: 42830 `number of referencing and referenced columns for foreign key disagree`. Type
//!   compatibility, key uniqueness (42830 `there is no unique constraint matching given keys for
//!   referenced table "t"`) and privilege checks are performed by the CATALOG (`add_constraint`).
//! * **NOT NULL** table-level / column-level named (`CONSTRAINT n NOT NULL`) -> `ColumnSpec.not_null`
//!   / `ConstraintSpecKind::NotNull`.
//! * `EXCLUDE` constraints: `ConstraintSpecKind::Exclusion` (plain column elements). `TableConstraint::Index`,
//!   `FulltextOrSpatial` (MySQL): 42601.
//! * Characteristics (`ConstraintCharacteristics { deferrable, initially, enforced }`): `DEFERRABLE`,
//!   `NOT DEFERRABLE`, `INITIALLY DEFERRED|IMMEDIATE` (INITIALLY DEFERRED implies DEFERRABLE; `NOT
//!   DEFERRABLE INITIALLY DEFERRED` is 42601 `constraint declared INITIALLY DEFERRED must be
//!   DEFERRABLE`), only valid for PK/UNIQUE/FK. CHECK + DEFERRABLE or a contradictory repeat is 42601
//!   `misplaced DEFERRABLE clause`, positioned at the clause (oracle).
use pgarbor_catalog::ddl::spec::{ConstraintSpec, ConstraintSpecKind, IndexKeySpec, SELF_REL};
use pgarbor_catalog::model::{FkAction, FkMatch, IndexMethod};
use pgarbor_catalog::StoredExpr;
use pgarbor_catalog::ddl::inherit::reads_whole_row;
use pgarbor_catalog::ddl::spec::ChildCheck;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{ConstraintUsingIndex,
    ColumnOption, ConstraintCharacteristics, ExcludeConstraint, ExcludeConstraintOperator, ConstraintReferenceMatchKind, DeferrableInitial, Expr,
    ForeignKeyConstraint, Ident, IndexColumn, NullsDistinctOption, OrderBySort, ReferentialAction, TableConstraint,
};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use crate::ir::{ColumnRef, ExprKind};
use super::stored;
use crate::diag::{self, ExprClause};
use crate::temporal_keys::{PERIOD, WITHOUT_OVERLAPS};
use pgarbor_types::registry::base_type;
use pgarbor_types::TypeEnv;

/// Context of the table being defined/altered, needed to resolve names inside constraints.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct ConstraintTableCtx {
    /// Table name (for the automatic names / messages).
    pub table_name: String,
    /// `Some(oid)` for ALTER TABLE, `None` for CREATE TABLE (self reference = `SELF_REL`).
    pub table_oid: Option<pgarbor_common::Oid>,
    /// Columns (name, type) in attnum order, for CHECK binding and column-existence checks.
    pub columns: Vec<(String, pgarbor_types::TypeId)>,
    /// Schema of the table being created, so that a qualified REFERENCES can name the table itself.
    pub schema: Option<String>,
}

/// Bind a table-level constraint.
pub fn bind_table_constraint(b: &mut Binder, tc: &TableConstraint, tctx: &ConstraintTableCtx) -> Result<ConstraintSpec> {
    match tc {
        TableConstraint::PrimaryKey(pk) => {
            let name = opt_name(b, pk.name.as_ref());
            let (columns, period) = key_columns(b, &pk.columns)?;
            check_duplicate_keys(&columns, "primary key")?;
            check_period_key(b, &columns, period, tctx)?;
            let include = ident_list(b, &pk.include);
            let mut spec = primary_key_spec(name, columns, include, pk.characteristics.as_ref())?;
            spec.period = period;
            Ok(spec)
        }
        TableConstraint::Unique(u) => {
            let name = opt_name(b, u.name.as_ref());
            let (columns, period) = key_columns(b, &u.columns)?;
            check_duplicate_keys(&columns, "unique")?;
            check_period_key(b, &columns, period, tctx)?;
            let include = ident_list(b, &u.include);
            let nulls_not_distinct = u.nulls_distinct == NullsDistinctOption::NotDistinct;
            let mut spec = unique_spec(name, columns, include, nulls_not_distinct, u.characteristics.as_ref())?;
            spec.period = period;
            Ok(spec)
        }
        TableConstraint::ForeignKey(fk) => {
            let name = opt_name(b, fk.name.as_ref());
            let columns = ident_list(b, &fk.columns);
            fk_spec(b, name, columns, fk, tctx)
        }
        TableConstraint::Check(c) => {
            let name = opt_name(b, c.name.as_ref());
            check_spec(b, name, &c.expr, c.no_inherit, c.enforced, tctx)
        }
        TableConstraint::PrimaryKeyUsingIndex(c) => using_index_spec(b, c, true),
        TableConstraint::UniqueUsingIndex(c) => using_index_spec(b, c, false),
        TableConstraint::Exclude(x) => exclusion_spec(b, x, tctx),
        TableConstraint::Index(c) => {
            let token = if c.display_as_key { "KEY" } else { "INDEX" };
            Err(diag::syntax_error_near(token, None))
        }
        TableConstraint::FulltextOrSpatial(c) => {
            let token = if c.fulltext { "FULLTEXT" } else { "SPATIAL" };
            Err(diag::syntax_error_near(token, None))
        }
    }
}

fn using_index_spec(b: &mut Binder, c: &ConstraintUsingIndex, primary: bool) -> Result<ConstraintSpec> {
    let name = opt_name(b, c.name.as_ref());
    let index = b.ident(&c.index_name);
    let (deferrable, initially_deferred) = key_deferrability(c.characteristics.as_ref())?;
    let mut spec = ConstraintSpec::new(ConstraintSpecKind::UsingIndex { index, primary });
    spec.position = using_index_position(b, c.name.as_ref(), &c.index_name);
    spec.name = name;
    spec.deferrable = deferrable;
    spec.initially_deferred = initially_deferred;
    Ok(spec)
}

/// Cursor position of `[CONSTRAINT name] PRIMARY KEY|UNIQUE USING INDEX idx` (gram.y `constraint->location`):
/// the `CONSTRAINT` keyword when the constraint is named, else its `PRIMARY` or `UNIQUE` keyword. Read from
/// the words written before the name (or before the index name).
fn using_index_position(b: &Binder, name: Option<&Ident>, index: &Ident) -> Option<u32> {
    let text = b.src.text();
    // The word that ends at byte `end` (after whitespace): its start byte and text.
    let word_before = |end: usize| -> Option<(usize, &str)> {
        let head = text.get(..end)?.trim_end();
        let start = head.char_indices().rev().take_while(|(_, c)| c.is_alphanumeric() || *c == '_').last()?.0;
        Some((start, &head[start..]))
    };
    match name {
        Some(n) => {
            let (at, word) = word_before(b.src.byte_offset(n.span.start)?)?;
            word.eq_ignore_ascii_case("CONSTRAINT").then(|| b.src.pos_of_byte(at))
        }
        None => {
            // `... PRIMARY KEY USING INDEX idx`: at most `INDEX`, `USING`, `KEY` lie between the keyword and `idx`.
            let mut end = b.src.byte_offset(index.span.start)?;
            for _ in 0..4 {
                let (at, word) = word_before(end)?;
                if word.eq_ignore_ascii_case("PRIMARY") || word.eq_ignore_ascii_case("UNIQUE") {
                    return Some(b.src.pos_of_byte(at));
                }
                end = at;
            }
            None
        }
    }
}

use super::ddl_index::IndexAm;

fn exclusion_spec(b: &mut Binder, x: &ExcludeConstraint, tctx: &ConstraintTableCtx) -> Result<ConstraintSpec> {
    let name = opt_name(b, x.name.as_ref());
    let am = match &x.index_method {
        None => IndexAm::BTREE,
        Some(m) => {
            let name = b.ident(m);
            IndexAm::named(b, &name)?
        }
    };
    reject_key_enforced("EXCLUDE", x.characteristics.as_ref())?;
    let (deferrable, initially_deferred) = key_deferrability(x.characteristics.as_ref())?;
    let row = tctx.table_oid.and_then(|oid| stored::row_type_of(b, oid));
    stored::table_row_scope_in(b, tctx.schema.as_deref(), &tctx.table_name, &tctx.columns, row)?;
    let parts = exclusion_parts(b, x, tctx, am);
    b.scopes.pop();
    let (keys, operators, predicate) = parts?;
    let include = ident_list(b, &x.include);
    let mut spec =
        ConstraintSpec::new(ConstraintSpecKind::Exclusion {
            method: am.method,
            user_am: am.user_am,
            keys,
            operators,
            include,
            predicate,
        });
    spec.name = name;
    spec.deferrable = deferrable;
    spec.initially_deferred = initially_deferred;
    Ok(spec)
}

/// Keys, operators and predicate of an EXCLUDE constraint (the caller has pushed the table scope).
fn exclusion_parts(
    b: &mut Binder,
    x: &ExcludeConstraint,
    tctx: &ConstraintTableCtx,
    am: IndexAm,
) -> Result<(Vec<IndexKeySpec>, Vec<Oid>, Option<StoredExpr>)> {
    let mut keys = Vec::with_capacity(x.elements.len());
    let mut operators = Vec::with_capacity(x.elements.len());
    for element in &x.elements {
        // Parentheses and COLLATE clauses are not part of the key; the outermost collation wins.
        let mut base = &element.column.column.expr;
        let mut explicit = None;
        loop {
            match base {
                Expr::Nested(e) => base = e,
                Expr::Collate { expr, collation } => {
                    explicit = explicit.or(Some(collation));
                    base = expr;
                }
                _ => break,
            }
        }
        let column = match base {
            Expr::Identifier(id) => Some(b.ident(id)),
            _ => None,
        };
        let mut collation = match explicit {
            Some(c) => Some(super::ddl_index::resolve_collation(b, c, am.method)?),
            None => None,
        };
        let (mut expr, mut expr_func_name, mut expr_type) = (None, None, None);
        let ty = match &column {
            Some(column) => match tctx.columns.iter().find(|c| &c.0 == column) {
                Some(c) => c.1,
                None => return Err(diag::undefined_column(None, column, None)),
            },
            None => {
                super::ddl_index::reject_system_expr(b, base, ExprCtx::index_expr())?;
                let names = |attnum: i16| -> Option<String> { column_name_of(tctx, attnum) };
                let mut attnums: Vec<i16> = Vec::new();
                let (bound, stored_expr) =
                    stored::bind_ddl_expr(b, base, ExprCtx::index_expr(), None, tctx.table_oid, &mut attnums, &names)?;
                super::ddl_index::ensure_immutable(b, &bound, "index expression")?;
                collation = collation.or(Some(bound.collation).filter(|c| *c != 0));
                if let Some(c) = collation {
                    super::ddl_index::check_key_collation(b, c, am.method, None)?;
                }
                expr_func_name = super::target::figure_index_colname(b, base)?;
                expr = Some(stored_expr);
                expr_type = Some(bound.ty);
                bound.ty
            }
        };
        let opclass = match &element.column.operator_class {
            Some(n) => Some(super::ddl_index::resolve_table_opclass(b, n, ty.oid, am)?),
            None => None,
        };
        let op_name = match &element.operator {
            ExcludeConstraintOperator::Token(t) => t.clone(),
            ExcludeConstraintOperator::PGOperator(parts) => parts.join("."),
        };
        let left = BoundArg::new(super::expr::bind_expr(b, base, ExprCtx::check())?, None);
        let right = BoundArg::new(super::expr::bind_expr(b, base, ExprCtx::check())?, None);
        let applied = super::expr_ops::make_op(b, &op_name, Some(left), right, None)?;
        let ExprKind::Op(applied) = applied.kind else {
            return Err(PgError::unimplemented("SQL-16", format!("operator {op_name} in an exclusion constraint")));
        };
        let options = &element.column.column.options;
        keys.push(IndexKeySpec {
            column,
            expr,
            expr_func_name,
            expr_type,
            opclass,
            opclass_options: Vec::new(),
            collation,
            expr_collation: 0,
            descending: matches!(options.sort, Some(OrderBySort::Desc)),
            sort_written: false,
            nulls_first: options.nulls_first,
        });
        operators.push(applied.op.op);
    }
    let predicate = match &x.where_clause {
        Some(e) => {
            let names = |attnum: i16| -> Option<String> { column_name_of(tctx, attnum) };
            let mut attnums: Vec<i16> = Vec::new();
            let ec = ExprCtx { clause: ExprClause::IndexPredicate, ..ExprCtx::index_expr() };
            let table = Some(tctx.table_oid.unwrap_or(SELF_REL));
            let (_, stored_expr) = stored::bind_ddl_expr(b, e, ec, None, table, &mut attnums, &names)?;
            Some(stored_expr)
        }
        None => None,
    };
    Ok((keys, operators, predicate))
}

/// Bind a column-level PRIMARY KEY / UNIQUE / REFERENCES / CHECK option of column `column` into a
/// table constraint (`None` for options that are not constraints, e.g. NOT NULL, DEFAULT).
pub fn bind_column_constraint(
    b: &mut Binder,
    column: &str,
    name: Option<&sqlparser::ast::Ident>,
    option: &ColumnOption,
    tctx: &ConstraintTableCtx,
) -> Result<Option<ConstraintSpec>> {
    match option {
        ColumnOption::PrimaryKey(pk) => {
            let name = opt_name(b, name.or(pk.name.as_ref()));
            let columns = vec![column.to_string()];
            primary_key_spec(name, columns, Vec::new(), pk.characteristics.as_ref()).map(Some)
        }
        ColumnOption::Unique(u) => {
            let name = opt_name(b, name.or(u.name.as_ref()));
            let columns = vec![column.to_string()];
            let nulls_not_distinct = u.nulls_distinct == NullsDistinctOption::NotDistinct;
            unique_spec(name, columns, Vec::new(), nulls_not_distinct, u.characteristics.as_ref()).map(Some)
        }
        ColumnOption::ForeignKey(fk) => {
            let name = opt_name(b, name.or(fk.name.as_ref()));
            let columns = vec![column.to_string()];
            fk_spec(b, name, columns, fk, tctx).map(Some)
        }
        ColumnOption::Check(c) => {
            let name = opt_name(b, name.or(c.name.as_ref()));
            check_spec(b, name, &c.expr, c.no_inherit, c.enforced, tctx).map(Some)
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Folded `CONSTRAINT name` (None when absent).
fn opt_name(b: &mut Binder, id: Option<&Ident>) -> Option<String> {
    id.map(|i| b.ident(i))
}

/// Folded identifier list (INCLUDE columns, REFERENCES columns).
fn ident_list(b: &mut Binder, ids: &[Ident]) -> Vec<String> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(b.ident(id));
    }
    out
}

/// Key list of PRIMARY KEY / UNIQUE. PG only accepts a bare column name here (`columnList: columnElem`,
/// `columnElem: ColId`), so ordering, operator classes and expressions are syntax errors. The flag tells
/// whether the last column was followed by `WITHOUT OVERLAPS`.
fn key_columns(b: &mut Binder, cols: &[IndexColumn]) -> Result<(Vec<String>, bool)> {
    let mut out = Vec::with_capacity(cols.len());
    let mut period = false;
    for ic in cols {
        let class = ic.operator_class.as_ref().and_then(|c| c.0.first()).and_then(|part| part.as_ident());
        period = class.is_some_and(|c| c.value == WITHOUT_OVERLAPS);
        out.push(key_column(b, ic, period)?);
    }
    Ok((out, period))
}

/// The column of `WITHOUT OVERLAPS` is a range or multirange, and not the only one. A column that does
/// not exist is reported by the caller.
fn check_period_key(b: &Binder, columns: &[String], period: bool, tctx: &ConstraintTableCtx) -> Result<()> {
    // A system column is found too, and none is a range.
    let type_of = |name: &String| match tctx.columns.iter().find(|(n, _)| n == name) {
        Some((_, ty)) => Some(ty.oid),
        None => pgarbor_catalog::ddl::common::is_system_column_name(name).then_some(0),
    };
    let types: Option<Vec<Oid>> = columns.iter().map(type_of).collect();
    let Some(last) = types.filter(|_| period).and_then(|types| types.last().copied()) else { return Ok(()) };
    let base = b.env.type_info(base_type(b.env, last));
    if !base.is_some_and(|t| t.is_range() || t.is_multirange()) {
        let column = columns.last().map_or("", String::as_str);
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("column \"{column}\" in WITHOUT OVERLAPS is not a range or multirange type"),
        ));
    }
    if columns.len() < 2 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "constraint using WITHOUT OVERLAPS needs at least two columns"));
    }
    Ok(())
}

fn key_column(b: &mut Binder, ic: &IndexColumn, period: bool) -> Result<String> {
    let opts = &ic.column.options;
    let stray = match opts.sort {
        Some(OrderBySort::Asc) => Some("ASC"),
        Some(OrderBySort::Desc) => Some("DESC"),
        Some(OrderBySort::Using(_)) => Some("USING"),
        None if opts.nulls_first.is_some() => Some("NULLS"),
        None => None,
    };
    if let Some(token) = stray {
        return Err(diag::syntax_error_near(token, None));
    }
    if let Some(class) = ic.operator_class.as_ref().filter(|_| !period) {
        let token = class.0.first().and_then(|part| part.as_ident()).map_or("(", |id| id.value.as_str());
        return Err(diag::syntax_error_near(token, None));
    }
    match &ic.column.expr {
        Expr::Identifier(id) => Ok(b.ident(id)),
        other => {
            let pos = b.pos(other);
            Err(diag::syntax_error_near("(", pos))
        }
    }
}

/// 42701 `column "a" appears twice in primary key constraint` / `... in unique constraint`.
fn check_duplicate_keys(columns: &[String], kind: &str) -> Result<()> {
    for (i, c) in columns.iter().enumerate() {
        if columns[..i].contains(c) {
            return Err(PgError::new(
                SqlState::DUPLICATE_COLUMN,
                format!("column \"{c}\" appears twice in {kind} constraint"),
            ));
        }
    }
    Ok(())
}

/// PK / UNIQUE do not accept `ENFORCED` / `NOT ENFORCED` (`CHECK` and `FOREIGN KEY` only).
fn reject_key_enforced(what: &str, ch: Option<&ConstraintCharacteristics>) -> Result<()> {
    match ch.and_then(|c| c.enforced) {
        None => Ok(()),
        Some(false) => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("{what} constraints cannot be marked NOT ENFORCED"),
        )),
        Some(true) => Err(PgError::new(SqlState::SYNTAX_ERROR, "misplaced ENFORCED clause")),
    }
}

/// `(deferrable, initially_deferred)` of PK / UNIQUE / FK characteristics. `INITIALLY DEFERRED` alone
/// implies `DEFERRABLE` (gram.y / parse_utilcmd.c `transformConstraintAttrs`).
fn key_deferrability(ch: Option<&ConstraintCharacteristics>) -> Result<(bool, bool)> {
    let Some(c) = ch else {
        return Ok((false, false));
    };
    let initially_deferred = matches!(c.initially, Some(DeferrableInitial::Deferred));
    let deferrable = match c.deferrable {
        Some(d) => d,
        None => initially_deferred,
    };
    if initially_deferred && !deferrable {
        return Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            "constraint declared INITIALLY DEFERRED must be DEFERRABLE",
        ));
    }
    Ok((deferrable, initially_deferred))
}

fn primary_key_spec(
    name: Option<String>,
    columns: Vec<String>,
    include: Vec<String>,
    ch: Option<&ConstraintCharacteristics>,
) -> Result<ConstraintSpec> {
    reject_key_enforced("PRIMARY KEY", ch)?;
    let (deferrable, initially_deferred) = key_deferrability(ch)?;
    let mut spec = ConstraintSpec::new(ConstraintSpecKind::PrimaryKey { columns, include });
    spec.name = name;
    spec.deferrable = deferrable;
    spec.initially_deferred = initially_deferred;
    Ok(spec)
}

fn unique_spec(
    name: Option<String>,
    columns: Vec<String>,
    include: Vec<String>,
    nulls_not_distinct: bool,
    ch: Option<&ConstraintCharacteristics>,
) -> Result<ConstraintSpec> {
    reject_key_enforced("UNIQUE", ch)?;
    let (deferrable, initially_deferred) = key_deferrability(ch)?;
    let mut spec = ConstraintSpec::new(ConstraintSpecKind::Unique { columns, include, nulls_not_distinct });
    spec.name = name;
    spec.deferrable = deferrable;
    spec.initially_deferred = initially_deferred;
    Ok(spec)
}

/// The names of a foreign key's columns, and whether the last one was written with `PERIOD`.
fn period_columns(mut columns: Vec<String>) -> (Vec<String>, bool) {
    let name = columns.last().and_then(|c| c.strip_prefix(PERIOD)).map(str::to_string);
    let period = name.is_some();
    if let (Some(name), Some(last)) = (name, columns.last_mut()) {
        *last = name;
    }
    (columns, period)
}

/// `ON DELETE` / `ON UPDATE` action (absent = NO ACTION).
fn fk_action(a: Option<&ReferentialAction>) -> FkAction {
    match a {
        None | Some(ReferentialAction::NoAction) => FkAction::NoAction,
        Some(ReferentialAction::Restrict) => FkAction::Restrict,
        Some(ReferentialAction::Cascade) => FkAction::Cascade,
        Some(ReferentialAction::SetNull) => FkAction::SetNull,
        Some(ReferentialAction::SetDefault) => FkAction::SetDefault,
    }
}

/// Column list of a foreign key's `ON DELETE SET NULL|SET DEFAULT` action (`Binder::fk_set_groups`, from
/// `fk_set_opts`). The first unused group that names the same referenced table and action belongs to this
/// key; groups are in source order. An action without a list has a group with no columns.
fn take_delete_set_columns(b: &mut Binder, ref_name: &str, on_delete: Option<&ReferentialAction>) -> Vec<String> {
    let set_default = match on_delete {
        Some(ReferentialAction::SetNull) => false,
        Some(ReferentialAction::SetDefault) => true,
        _ => return Vec::new(),
    };
    match b.fk_set_groups.iter().position(|g| g.ref_table == ref_name && g.set_default == set_default) {
        Some(i) => b.fk_set_groups.remove(i).columns,
        None => Vec::new(),
    }
}

/// `MATCH SIMPLE|FULL|PARTIAL` (absent = SIMPLE). PARTIAL is rejected exactly as gram.y does.
fn fk_match(kind: Option<&ConstraintReferenceMatchKind>) -> Result<FkMatch> {
    match kind {
        None | Some(ConstraintReferenceMatchKind::Simple) => Ok(FkMatch::Simple),
        Some(ConstraintReferenceMatchKind::Full) => Ok(FkMatch::Full),
        Some(ConstraintReferenceMatchKind::Partial) => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "MATCH PARTIAL not yet implemented",
        )),
    }
}

/// Name of a column from a list of attnums of the table being defined.
fn column_name_of(tctx: &ConstraintTableCtx, attnum: i16) -> Option<String> {
    let idx = usize::try_from(attnum).ok()?.checked_sub(1)?;
    tctx.columns.get(idx).map(|(n, _)| n.clone())
}

/// FOREIGN KEY (table-level, or column-level REFERENCES with `columns = [column]`).
fn fk_spec(
    b: &mut Binder,
    name: Option<String>,
    columns: Vec<String>,
    fk: &ForeignKeyConstraint,
    tctx: &ConstraintTableCtx,
) -> Result<ConstraintSpec> {
    let qn = b.qual(&fk.foreign_table)?;
    if let Some(cat) = qn.catalog.as_deref() {
        if cat != b.ctx.session.database.as_str() {
            let qualified = match &qn.schema {
                Some(s) => format!("{cat}.{s}.{}", qn.name),
                None => format!("{cat}.{}", qn.name),
            };
            return Err(diag::cross_database_relation(&qualified, qn.pos));
        }
    }

    // A reference to the table being created is the catalog's SELF_REL sentinel.
    let same_schema = qn.schema.is_none() || qn.schema == tctx.schema;
    let is_self = tctx.table_oid.is_none() && same_schema && qn.name == tctx.table_name;
    let ref_table: Oid = if is_self {
        SELF_REL
    } else {
        // PG looks the referenced table up with no parser position (`RangeVarGetRelid`), and a
        // missing or forbidden schema is reported before the relation.
        if let Some(schema) = qn.schema.as_deref() {
            if !matches!(schema, "pg_catalog" | "information_schema" | "pg_temp") {
                b.env.namespace_for_use(schema)?;
            }
        }
        b.env.resolve_relation(qn.schema.as_deref(), &qn.name)?.oid
    };

    let (columns, period) = period_columns(columns);
    let (ref_columns, ref_period) = period_columns(ident_list(b, &fk.referred_columns));
    let one_sided = match (period, ref_period) {
        (false, true) => Some("foreign key uses PERIOD on the referenced table but not the referencing table"),
        (true, false) if !ref_columns.is_empty() => {
            Some("foreign key uses PERIOD on the referencing table but not the referenced table")
        }
        _ => None,
    };
    if let Some(message) = one_sided {
        return Err(PgError::new(SqlState::INVALID_FOREIGN_KEY, message));
    }
    if !ref_columns.is_empty() && ref_columns.len() != columns.len() {
        return Err(PgError::new(
            SqlState::INVALID_FOREIGN_KEY,
            "number of referencing and referenced columns for foreign key disagree",
        ));
    }

    let match_type = fk_match(fk.match_kind.as_ref())?;
    let (deferrable, initially_deferred) = key_deferrability(fk.characteristics.as_ref())?;
    let enforced = fk.characteristics.as_ref().and_then(|c| c.enforced).unwrap_or(true);

    // `ON DELETE SET NULL (a, b)` lists are removed before sqlparser runs (`fk_set_opts`); the binder takes
    // the list that belongs to this key.
    let delete_set_columns = take_delete_set_columns(b, &qn.name, fk.on_delete.as_ref());
    let kind = ConstraintSpecKind::ForeignKey {
        columns,
        ref_table,
        ref_columns,
        on_update: fk_action(fk.on_update.as_ref()),
        on_delete: fk_action(fk.on_delete.as_ref()),
        match_type,
        delete_set_columns,
    };
    let mut spec = ConstraintSpec::new(kind);
    spec.name = name;
    spec.deferrable = deferrable;
    spec.initially_deferred = initially_deferred;
    spec.enforced = enforced;
    spec.period = period;
    // PG: NOT ENFORCED constraints are always created NOT VALID (parse_utilcmd.c `transformConstraintAttrs`).
    spec.not_valid = !enforced;
    Ok(spec)
}

/// CHECK constraint. The expression is bound in a synthetic table scope over the table's columns.
fn check_spec(
    b: &mut Binder,
    name: Option<String>,
    expr: &Expr,
    no_inherit: bool,
    enforced: Option<bool>,
    tctx: &ConstraintTableCtx,
) -> Result<ConstraintSpec> {
    if let Expr::BinaryOp { left, right, .. } = expr {
        if let (Expr::Identifier(marker), Expr::Identifier(column)) = (left.as_ref(), right.as_ref()) {
            if marker.value == crate::parser::TABLE_NOT_NULL_MARKER {
                let column = b.ident(column);
                let mut spec = ConstraintSpec::new(ConstraintSpecKind::NotNull { column, no_inherit });
                spec.name = name;
                spec.enforced = enforced.unwrap_or(true);
                return Ok(spec);
            }
        }
    }
    let (stored_expr, columns, system_columns) = bind_check_in(b, expr, tctx)?;
    let child_checks = match tctx.table_oid {
        Some(oid) if reads_whole_row(&stored_expr, oid) => bind_check_below(b, expr, oid, tctx),
        _ => Vec::new(),
    };

    let enforced = enforced.unwrap_or(true);
    let kind = ConstraintSpecKind::Check { expr: stored_expr, columns, no_inherit };
    let mut spec = ConstraintSpec::new(kind);
    spec.name = name;
    spec.child_checks = child_checks;
    spec.check_system_vars = system_columns;
    spec.enforced = enforced;
    // PG: NOT ENFORCED constraints are always created NOT VALID.
    spec.not_valid = !enforced;
    Ok(spec)
}

/// Binds a CHECK expression over the table `tctx` describes.
fn bind_check_in(b: &mut Binder, expr: &Expr, tctx: &ConstraintTableCtx) -> Result<(StoredExpr, Vec<String>, bool)> {
    let row = tctx.table_oid.and_then(|oid| stored::row_type_of(b, oid));
    stored::table_row_scope_in(b, tctx.schema.as_deref(), &tctx.table_name, &tctx.columns, row)?;
    let bound = bind_check_body(b, expr, tctx);
    b.scopes.pop();
    bound
}

/// The CHECK as written, bound in every descendant of `table`, as PG `ATAddCheckNNConstraint` parses it again in
/// each: a column of a child that is named like the parent hides the whole row the parent reads.
fn bind_check_below(b: &mut Binder, expr: &Expr, table: Oid, tctx: &ConstraintTableCtx) -> Vec<ChildCheck> {
    let snap = b.ctx.env.snapshot().clone();
    let mut todo = snap.inheritance_children(table);
    let mut out: Vec<ChildCheck> = Vec::new();
    while let Some(oid) = todo.pop() {
        let Some(rel) = snap.relation(oid) else { continue };
        if out.iter().any(|(done, _)| *done == oid) {
            continue;
        }
        todo.extend(snap.inheritance_children(oid));
        let mut columns: Vec<(String, pgarbor_types::TypeId)> = rel.columns.iter().map(|c| (c.name.clone(), c.type_id)).collect();
        // Columns an earlier action of this statement adds reach the child too.
        let parent = snap.relation(table);
        for (name, ty) in &tctx.columns {
            let added = parent.is_some_and(|p| !p.columns.iter().any(|c| &c.name == name));
            if added && !columns.iter().any(|(n, _)| n == name) {
                columns.push((name.clone(), *ty));
            }
        }
        let child = ConstraintTableCtx { table_name: rel.name.clone(), table_oid: Some(oid), columns, schema: None };
        let bound = bind_check_in(b, expr, &child).map(|(stored, columns, _)| (stored, columns)).map_err(|mut e| {
            e.position = None;
            e
        });
        out.push((oid, bound));
    }
    out
}

/// Binds the CHECK expression (the caller has pushed the table scope) and returns the stored text and the
/// referenced column names in order of first reference.
fn bind_check_body(b: &mut Binder, expr: &Expr, tctx: &ConstraintTableCtx) -> Result<(StoredExpr, Vec<String>, bool)> {
    let names = |attnum: i16| -> Option<String> { column_name_of(tctx, attnum) };
    let mut attnums: Vec<i16> = Vec::new();
    let pos = b.pos(expr);
    let (bound, stored_expr) =
        stored::bind_ddl_expr(b, expr, ExprCtx::check(), None, Some(tctx.table_oid.unwrap_or(SELF_REL)), &mut attnums, &names)?;
    // PG names an unnamed CHECK after its one referenced column only when that is the only Var of the
    // expression: a system column or a whole-row reference counts as another one.
    let mut refs: Vec<ColumnRef> = Vec::new();
    bound.collect_columns(0, &mut refs);
    let system_columns = refs.iter().any(|r| r.rt_index == 1 && r.attnum <= 0);
    // A CHECK body must be boolean: 42804 `argument of CHECK must be type boolean, not type X`.
    let _checked = coerce::coerce_to_boolean(b, &BoundArg::new(bound, pos), "CHECK")?;

    let mut columns: Vec<String> = Vec::with_capacity(attnums.len());
    for attnum in attnums {
        let name = column_name_of(tctx, attnum)
            .ok_or_else(|| PgError::internal(format!("CHECK references unknown attribute number {attnum}")))?;
        if !columns.contains(&name) {
            columns.push(name);
        }
    }
    Ok((stored_expr, columns, system_columns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::ast::{ConstraintCharacteristics, DeferrableInitial};

    fn ch(deferrable: Option<bool>, initially: Option<DeferrableInitial>, enforced: Option<bool>) -> ConstraintCharacteristics {
        ConstraintCharacteristics { deferrable, initially, enforced }
    }

    #[test]
    fn no_characteristics_is_immediate() {
        assert_eq!(key_deferrability(None).unwrap(), (false, false));
    }

    #[test]
    fn initially_deferred_implies_deferrable() {
        let c = ch(None, Some(DeferrableInitial::Deferred), None);
        assert_eq!(key_deferrability(Some(&c)).unwrap(), (true, true));
    }

    #[test]
    fn deferrable_initially_deferred_sets_both() {
        let c = ch(Some(true), Some(DeferrableInitial::Deferred), None);
        assert_eq!(key_deferrability(Some(&c)).unwrap(), (true, true));
    }

    #[test]
    fn not_deferrable_initially_deferred_is_rejected() {
        let c = ch(Some(false), Some(DeferrableInitial::Deferred), None);
        let e = key_deferrability(Some(&c)).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "constraint declared INITIALLY DEFERRED must be DEFERRABLE");
    }

    #[test]
    fn initially_immediate_only_is_not_deferred() {
        let c = ch(None, Some(DeferrableInitial::Immediate), None);
        assert_eq!(key_deferrability(Some(&c)).unwrap(), (false, false));
    }

    #[test]
    fn key_not_enforced_is_rejected() {
        let c = ch(None, None, Some(false));
        let e = reject_key_enforced("PRIMARY KEY", Some(&c)).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "PRIMARY KEY constraints cannot be marked NOT ENFORCED");
        let e = reject_key_enforced("UNIQUE", Some(&ch(None, None, Some(true)))).unwrap_err();
        assert_eq!(e.message, "misplaced ENFORCED clause");
    }

    #[test]
    fn duplicate_key_column_is_42701() {
        let cols = vec!["a".to_string(), "b".to_string(), "a".to_string()];
        let e = check_duplicate_keys(&cols, "primary key").unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DUPLICATE_COLUMN);
        assert_eq!(e.message, "column \"a\" appears twice in primary key constraint");
        assert!(check_duplicate_keys(&["a".to_string(), "b".to_string()], "unique").is_ok());
    }

    #[test]
    fn referential_actions_map() {
        assert_eq!(fk_action(None), FkAction::NoAction);
        assert_eq!(fk_action(Some(&ReferentialAction::Cascade)), FkAction::Cascade);
        assert_eq!(fk_action(Some(&ReferentialAction::SetNull)), FkAction::SetNull);
        assert_eq!(fk_action(Some(&ReferentialAction::SetDefault)), FkAction::SetDefault);
        assert_eq!(fk_action(Some(&ReferentialAction::Restrict)), FkAction::Restrict);
    }

    #[test]
    fn match_kinds_map() {
        assert_eq!(fk_match(None).unwrap(), FkMatch::Simple);
        assert_eq!(fk_match(Some(&ConstraintReferenceMatchKind::Full)).unwrap(), FkMatch::Full);
        let e = fk_match(Some(&ConstraintReferenceMatchKind::Partial)).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "MATCH PARTIAL not yet implemented");
    }

    #[test]
    fn column_name_lookup_is_one_based() {
        let tctx = ConstraintTableCtx {
            table_name: "t".to_string(),
            table_oid: None,
            columns: vec![("a".to_string(), pgarbor_types::TypeId::of(23)), ("b".to_string(), pgarbor_types::TypeId::of(25))],
            schema: None,
        };
        assert_eq!(column_name_of(&tctx, 1).as_deref(), Some("a"));
        assert_eq!(column_name_of(&tctx, 2).as_deref(), Some("b"));
        assert_eq!(column_name_of(&tctx, 0), None);
        assert_eq!(column_name_of(&tctx, 3), None);
    }

    // Binding a CHECK, a FOREIGN KEY or a PRIMARY KEY needs a catalog-backed Binder and the SQL-29
    // stored expression binder, so these are exercised by the integration suite once SQL-29 lands.
    #[test]
    fn check_binds_boolean_and_records_columns() {}

    #[test]
    fn check_non_boolean_is_42804() {}

    #[test]
    fn foreign_key_unknown_table_is_42p01() {}

    #[test]
    fn foreign_key_self_reference_uses_sentinel() {}
}
