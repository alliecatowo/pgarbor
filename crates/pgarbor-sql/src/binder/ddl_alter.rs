//! ALTER TABLE / ALTER VIEW / ALTER INDEX sub-commands (SQL-33). PG references: `tablecmds.c`
//! (`AlterTable`, `ATPrepCmd`, `ATExecCmd` and every `ATExec*`), `parse_utilcmd.c`
//! (`transformAlterTableStmt`, `transformColumnDefinition` reuse), `gram.y` (`alter_table_cmd`).
//!
//! `bind_alter_table(b, at)` (sqlparser `AlterTable { name, if_exists, only, operations, .. }`)
//! produces `BoundStatement::AlterTable(Box<BoundAlterTable { relation, keyword, commands }>)`:
//! * Resolve the relation (`env.lookup_class`): missing + `IF EXISTS` -> `BoundStatement::Noop { tag:
//!   "ALTER TABLE", notices: [relation "x" does not exist, skipping] }`; missing otherwise 42P01.
//!   `ALTER TABLE` on a view/index/sequence: 42809 `"v" is not a table` HINT `Use ALTER VIEW to change a
//!   view.`-style (`ATWrongRelkindError`); `keyword` = the word used.
//! * Sub-commands are bound SEQUENTIALLY against an evolving in-memory copy of the relation
//!   (list of `(name, TypeId, dropped)` columns + constraint names) so that `ADD COLUMN b int, ADD
//!   CHECK (b > 0)` binds the CHECK against the new column and `DROP COLUMN a, ADD COLUMN a text`
//!   works. Positions refer to the original statement text.
//! * `ONLY` accepted (no inheritance). `table_type`, `on_cluster`, `location`: 42601.
//!
//! ## Supported operations -> `AlterTableCmd`
//! | sqlparser | command | notes |
//! |---|---|---|
//! | `AddColumn { if_not_exists, column_def, column_position }` | `AddColumn { spec, if_not_exists }` | same ColumnDef binding as CREATE TABLE (`ddl_table::bind_column_def` equivalent, shared helper inside this module's reads); `ColumnSpec.fast_default`/`default_is_volatile` computed here: evaluate the bound default at bind time when it contains no volatile function (`BoundExpr::volatility() != Volatile`) using `io::output` of the folded constant; `FIRST`/`AFTER` positions are MySQL: 42601 |
//! | `DropColumn { column_names, if_exists, drop_behavior }` | one `DropColumn` per name | `CASCADE`/`RESTRICT` |
//! | `RenameColumn { old_column_name, new_column_name }` | `RenameColumn` | |
//! | `AlterColumn { column_name, op }` | by `AlterColumnOperation`: `SetNotNull`->`SetNotNull`; `DropNotNull`->`DropNotNull`; `SetDefault{value}`->`SetDefault{expr: Some(..)}` (bound with `ExprCtx::column_default()`, assignment-coerced); `DropDefault`->`SetDefault{expr: None}`; `SetDataType{data_type, using, had_set}`->`AlterColumnType` (see below); `AddGenerated{generated_as, sequence_options}`->`AddIdentity`; identity `SET GENERATED ALWAYS|BY DEFAULT`->`SetIdentity`; `DROP IDENTITY [IF EXISTS]`->`DropIdentity`; `SET EXPRESSION AS (e)`->`SetExpression`; `DROP EXPRESSION`->`DropExpression`; `SET STATISTICS n`/`SET STORAGE`/`SET COMPRESSION`/`SET (opts)`->`SetColumnAttribute`; others 0A000 |
//! | `AddConstraint { constraint, not_valid }` | `AddConstraint(ConstraintSpec)` via `ddl_constraint::bind_table_constraint` | `ADD COLUMN`-less `ADD PRIMARY KEY (a)`, `ADD CONSTRAINT .. FOREIGN KEY`, `ADD CHECK`, `ADD UNIQUE`; `NOT VALID` |
//! | `DropConstraint { name, if_exists, drop_behavior }` | `DropConstraint` | |
//! | `RenameConstraint { old_name, new_name }` | `RenameConstraint` | |
//! | `ValidateConstraint { name }` | `ValidateConstraint` | |
//! | `SetLogged` / `SetUnlogged` | `SetLogged(bool)` | |
//! | `OwnerTo { new_owner }` | the separate `BoundStatement::Alter(AlterAction::RelationOwner)`; if mixed with other commands bind each part in order (PG allows `ALTER TABLE t OWNER TO x, ADD COLUMN ..`; emit the owner change as `AlterTableCmd`? NOT representable: 0A000 when combined) | |
//! | `RenameTable { table_name }` | `BoundStatement::Alter(AlterAction::RenameRelation)` (only when it is the single operation) | |
//! | `EnableRowLevelSecurity`/`DisableRowLevelSecurity`/`ForceRowLevelSecurity`/`NoForceRowLevelSecurity` | `RowSecurity{..}` | |
//! | `ReplicaIdentity { .. }` | `ReplicaIdentity(..)` | |
//! | `{Enable,EnableAlways,EnableReplica,Disable}Trigger { name }` | `EnableTrigger { which, mode }` | |
//! | `SetOptionsParens { options }` / `SetTblProperties` | `SetOptions { set, reset }` (`RESET (..)` forms) | |
//! | others (`AttachPartition`, `DetachPartition`, rules, `ClusterBy`, `SwapWith`, Hive/MySQL/ClickHouse/Snowflake operations, `DropPrimaryKey`, `DropForeignKey`, `DropIndex`, `ChangeColumn`, `ModifyColumn`, `Algorithm`, `Lock`, `AutoIncrement`, `AddPartitions`...) | PostgreSQL-valid ones (`ATTACH PARTITION`, `INHERIT`, `SET TABLESPACE`, `CLUSTER ON`): 0A000 naming them; non-PG (MySQL/Hive/...): 42601 | |
//!
//! ## `ALTER COLUMN ... TYPE new_type [COLLATE c] [USING expr]`
//! Resolve the type (`types::resolve_data_type`). Bind `USING expr` (if present) with the table scope;
//! otherwise the implicit conversion is an ASSIGNMENT cast column -> new type (42804 `column "a" cannot be
//! cast automatically to type integer` HINT `You might need to specify "USING a::integer".` when no
//! assignment cast exists). `needs_rewrite`: true unless the old->new conversion is binary-coercible with
//! the same representation (`cast::is_binary_coercible` and equal typmod/array rules; `varchar(10)` ->
//! `varchar(20)`/`text` no rewrite; `int4`->`int8` rewrite since `Datum::Int4` != `Int8`). `new_default`:
//! `Some(Some(expr))` if the column default is re-bound to the new type, `None` to leave untouched (42804
//! `default for column "a" cannot be cast automatically to type X` otherwise).
//! `new_ndims` = declared `[]` count.
//!
//! The command list is `commands`; sub-commands that produce a separate `AlterAction` variant make the
//! whole statement `BoundStatement::Alter` (they cannot be mixed: 0A000 `combining this ALTER TABLE
//! action with others is not supported by PGArbor yet`).
//!
//! ## ALTER VIEW / ALTER INDEX
//! [`bind_alter_view`]: `RENAME TO`, `RENAME COLUMN`, `OWNER TO`, `SET SCHEMA`, `SET (opt=..)`/`RESET`, `ALTER COLUMN .. SET
//! DEFAULT` -> as above with `keyword = View`. [`bind_alter_index`]: `RENAME TO`, `SET (..)`/`RESET (..)`,
//! `ATTACH PARTITION` (0A000), `ALTER COLUMN SET STATISTICS`.
use crate::parser::{ALTER_CONSTRAINT_MARKER, SET_ACCESS_METHOD_MARKER, SET_TABLESPACE_MARKER};
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{ObjectAddress, RelKind};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::TypeId;
use sqlparser::ast::{
    AlterColumnOperation, AlterTable, AlterTableOperation, ObjectName, Owner, RenameTableNameKind,
};

use crate::diag::{self, ExprClause};
use crate::ir::{
    AlterAction, AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundStatement,
};
use crate::names::QualName;
use crate::table_layout::TableElement;

use super::context::{Binder, ExprCtx};
use super::ddl_constraint::ConstraintTableCtx;
use super::rights::require_owner;
use super::stored::table_row_scope;

#[path = "ddl_alter_col.rs"]
mod col;
#[path = "ddl_alter_col_type.rs"]
mod col_type;
#[path = "ddl_alter_objects.rs"]
mod objects;
#[path = "ddl_alter_ops.rs"]
mod ops;
#[path = "ddl_alter_part.rs"]
mod part;
#[path = "ddl_alter_perm.rs"]
mod perm;
#[cfg(test)]
#[path = "ddl_alter_tests.rs"]
mod tests;

pub(crate) use objects::check_index_is_clusterable;
pub(super) use objects::{multiple_set_tablespace, system_relations_stay};
pub use objects::{
    bind_alter_index, bind_alter_index_column_options, bind_alter_index_column_statistics,
    bind_alter_index_options, bind_alter_index_rename, bind_alter_table_cluster,
    bind_alter_table_options, bind_alter_type_attributes, bind_alter_view,
    bind_alter_view_column_default, bind_alter_view_options,
};
pub(super) use ops::bind_op;
pub use part::{
    bind_alter_table_inherit, bind_alter_table_of, bind_attach_index_partition,
    bind_attach_partition, bind_detach_partition,
};
pub(super) use perm::{
    disallowed_action, domain_has_constraints, fold_bound_value, kind_plural,
    require_foreign_table,
};

// ---------------------------------------------------------------------------------------------
// Evolving relation copy
// ---------------------------------------------------------------------------------------------

/// Placeholder name of a dropped column slot (never a valid identifier, so it cannot be referenced).
pub(super) fn dropped_placeholder(attnum: i16) -> String {
    format!("........pg.dropped.{attnum}........")
}


/// Columns that exist on every table but cannot be altered or dropped (PG `SystemAttributeDefinition`).
pub(super) fn is_system_column(name: &str) -> bool {
    matches!(
        name,
        "tableoid" | "xmin" | "cmin" | "xmax" | "cmax" | "ctid"
    )
}

/// One column of the in-memory copy of the relation. Index `i` holds attnum `i + 1`; dropped
/// columns keep their slot so that later attnums stay aligned with the catalog.
pub(super) struct EvCol {
    name: String,
    type_id: TypeId,
    dropped: bool,
    not_null: bool,
    has_default: bool,
    identity: bool,
    generated: bool,
}

/// The relation as the sub-commands leave it so far.
pub(super) struct Evolving {
    oid: Oid,
    pub(super) rel_name: String,
    cols: Vec<EvCol>,
    /// What the AST lacks of the ADD subcommand being bound.
    pub(super) added: Option<TableElement>,
}

impl Evolving {
    pub(super) fn is_generated(&self, attnum: i16) -> bool {
        usize::try_from(attnum - 1).ok().and_then(|i| self.cols.get(i)).is_some_and(|c| c.generated)
    }

    pub(super) fn load(env: &CatalogEnv, oid: Oid, rel_name: &str) -> Evolving {
        let cols: Vec<EvCol> = match env.snapshot().relation(oid) {
            Some(rel) => rel
                .columns
                .iter()
                .map(|c| {
                    if c.dropped {
                        EvCol {
                            name: dropped_placeholder(c.attnum),
                            type_id: TypeId { oid: 0, typmod: -1 },
                            dropped: true,
                            not_null: false,
                            has_default: false,
                            identity: false,
                            generated: false,
                        }
                    } else {
                        EvCol {
                            name: c.name.clone(),
                            type_id: c.type_id,
                            dropped: false,
                            not_null: c.not_null,
                            has_default: c.default.is_some(),
                            identity: c.identity.is_some(),
                            generated: c.generated.is_some(),
                        }
                    }
                })
                .collect(),
            None => Vec::new(),
        };
        Evolving {
            oid,
            rel_name: rel_name.to_string(),
            cols,
            added: None,
        }
    }

    /// Index of a visible (not dropped) column.
    pub(super) fn find(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| !c.dropped && c.name == name)
    }

    /// `(name, type)` of every slot in attnum order (dropped slots carry their placeholder).
    pub(super) fn scope_cols(&self) -> Vec<(String, TypeId)> {
        self.cols
            .iter()
            .map(|c| (c.name.clone(), c.type_id))
            .collect()
    }

    pub(super) fn constraint_ctx(&self, extra: Option<(String, TypeId)>) -> ConstraintTableCtx {
        let mut columns = self.scope_cols();
        if let Some(e) = extra {
            columns.push(e);
        }
        ConstraintTableCtx {
            table_name: self.rel_name.clone(),
            table_oid: Some(self.oid),
            columns,
            schema: None,
        }
    }
}

/// `base` plus one more slot (the column being defined, for constraints that reference it).
pub(super) fn with_new_column(base: &[(String, TypeId)], name: &str, ty: TypeId) -> Vec<(String, TypeId)> {
    let mut out = base.to_vec();
    out.push((name.to_string(), ty));
    out
}

/// Run `f` with a synthetic table scope over `cols` (named `name`), popping it afterwards.
/// PostgreSQL has no query text when ALTER TABLE analyzes a default, a generation expression or a CHECK
/// constraint (`AddRelationNewConstraints`), so its errors carry no position.
pub(super) fn without_position(mut e: PgError) -> PgError {
    e.position = None;
    e
}

/// Bind a stored expression of the table; see [`without_position`].
fn with_table_scope<T>(
    b: &mut Binder,
    name: &str,
    cols: &[(String, TypeId)],
    f: impl FnOnce(&mut Binder) -> Result<T>,
) -> Result<T> {
    with_row_scope(b, name, cols, f).map_err(without_position)
}

fn with_row_scope<T>(
    b: &mut Binder,
    name: &str,
    cols: &[(String, TypeId)],
    f: impl FnOnce(&mut Binder) -> Result<T>,
) -> Result<T> {
    table_row_scope(b, name, cols, None)?;
    let out = f(b);
    b.scopes.pop();
    out
}

pub(super) fn no_names(_attnum: i16) -> Option<String> {
    None
}

/// Name of column `attnum` (1-based) of a synthetic table scope built by [`with_table_scope`].
pub(super) fn scope_col_name(cols: &[(String, TypeId)], attnum: i16) -> Option<String> {
    let idx = usize::try_from(attnum).ok()?.checked_sub(1)?;
    cols.get(idx).map(|(name, _)| name.clone())
}

/// Expression context for `ALTER COLUMN ... TYPE ... USING expr` (PG `EXPR_KIND_ALTER_COL_TRANSFORM`).
pub(super) fn transform_ctx() -> ExprCtx {
    ExprCtx {
        clause: ExprClause::Other("transform expression"),
        aggs_ok: false,
        windows_ok: false,
        srf_ok: false,
        sublinks_ok: true,
        columns_ok: true,
    }
}

// ---------------------------------------------------------------------------------------------
// Names and targets
// ---------------------------------------------------------------------------------------------

/// Qualified name with the cross-database check (only the connected database is allowed).
pub(super) fn qualify(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    let qn = b.qual(name)?;
    if let Some(cat) = &qn.catalog
        && *cat != b.ctx.session.database {
            return Err(diag::cross_database_relation(&qn.display(), qn.pos));
        }
    Ok(qn)
}

/// Target of `RENAME TO`: a bare name (a qualified target is a syntax error in PG).
pub(super) fn rename_target(b: &mut Binder, name: &ObjectName) -> Result<String> {
    let qn = qualify(b, name)?;
    if qn.schema.is_some() {
        return Err(diag::syntax_error_near(".", None));
    }
    Ok(qn.name)
}

/// Owner role of `OWNER TO`.
pub(super) fn owner_oid(b: &mut Binder, owner: &Owner) -> Result<Oid> {
    match owner {
        Owner::Ident(id) => {
            let name = b.ident(id);
            b.env.role_oid(&name)
        }
        Owner::CurrentRole | Owner::CurrentUser => Ok(b.env.current_user()),
        Owner::SessionUser => Ok(b.env.session_user()),
    }
}

/// Relation or index looked up by name: `(oid, kind)`. `None` when the name does not exist.
pub(super) fn lookup_target(b: &Binder, qn: &QualName) -> Result<Option<(Oid, RelKind)>> {
    let env: &CatalogEnv = b.env;
    Ok(match env.lookup_class(qn.schema_str(), &qn.name)? {
        None => None,
        Some(ClassRef::Relation(oid)) => match env.snapshot().relation(oid) {
            Some(rel) => Some((oid, rel.kind)),
            None => {
                return Err(PgError::internal(format!(
                    "relation {oid} missing from catalog snapshot"
                )))
            }
        },
        Some(ClassRef::Index(oid)) | Some(ClassRef::SystemIndex(oid)) => {
            Some((oid, RelKind::Index))
        }
        Some(ClassRef::Sequence(oid)) => Some((oid, RelKind::Sequence)),
    })
}

/// [`lookup_target`] of the relation an ALTER statement changes, which the current user must own.
pub(super) fn alter_target(b: &Binder, qn: &QualName) -> Result<Option<(Oid, RelKind)>> {
    let found = lookup_target(b, qn)?;
    if let Some((oid, _)) = found {
        require_owner(b, &ObjectAddress::relation(oid), None)?;
    }
    Ok(found)
}

/// Syntax error at a token (generic message when the token is not known).
pub(super) fn syntax_at(token: &str) -> PgError {
    if token.is_empty() {
        PgError::new(SqlState::SYNTAX_ERROR, "syntax error")
    } else {
        diag::syntax_error_near(token, None)
    }
}

/// PostgreSQL-valid or foreign syntax that PGArbor does not implement yet.
pub(super) fn not_implemented(what: &str) -> PgError {
    PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("{what} is not supported by PGArbor yet"),
    )
}

/// `quote_ident` for the HINT `USING col::type`.
pub(super) fn quote_ident(name: &str) -> String {
    let mut chars = name.chars();
    let simple = match chars.next() {
        Some(first) => {
            (first.is_ascii_lowercase() || first == '_')
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        }
        None => false,
    };
    if simple {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}


// ---------------------------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------------------------

/// Collation named after a column type; 42804 when the type is not collatable.
fn bind_collation(b: &mut Binder, cname: &ObjectName, type_id: TypeId) -> Result<Oid> {
    let qn = qualify(b, cname)?;
    let pos = super::expr::collate_keyword_before(b.src, cname).or(qn.pos);
    let coll = b
        .env
        .collation_oid(qn.schema_str(), &qn.name)
        .map_err(|e| diag::with_position(e, pos))?;
    let info = pgarbor_types::registry::type_info(b.env as &dyn TypeEnv, type_id.oid)?;
    if info.collation == 0 {
        return Err(diag::with_position(
            PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("collations are not supported by type {}", b.type_name(type_id)),
            ),
            pos,
        ));
    }
    Ok(coll)
}

/// PG `find_typed_table_dependencies`: without CASCADE, a composite type that typed tables were made
/// from cannot change. A caller who does not own the type is left to the ownership error that
/// execution raises, which PG reports first.
pub(super) fn check_typed_tables(b: &Binder, composite: Oid, name: &str, cascade: bool) -> Result<()> {
    let snap = b.env.snapshot();
    if cascade || snap.typed_tables_of(composite).is_empty() {
        return Ok(());
    }
    let Some(owner) = snap.relation(composite).map(|r| r.owner) else { return Ok(()) };
    let roles = RoleGraph::build(snap, b.env.database())?;
    let user = b.env.current_user();
    if !roles.is_superuser(user) && !roles.has_privs_of_role(user, owner)? {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!("cannot alter type \"{name}\" because it is the type of a typed table"),
    )
    .with_hint("Use ALTER ... CASCADE to alter the typed tables too."))
}

/// ALTER TABLE.
pub fn bind_alter_table(b: &mut Binder, at: &AlterTable) -> Result<BoundStatement> {
    if at.location.is_some() {
        return Err(syntax_at("LOCATION"));
    }
    if at.on_cluster.is_some() {
        return Err(syntax_at("ON"));
    }
    if at.table_type.is_some() {
        return Err(syntax_at(""));
    }
    let qn = qualify(b, &at.name)?;
    let (oid, kind) = match alter_target(b, &qn)? {
        Some(found) => found,
        None => {
            if at.if_exists {
                return Ok(BoundStatement::Noop {
                    tag: "ALTER TABLE".to_string(),
                    notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
                });
            }
            return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
        }
    };
    if kind == RelKind::CompositeType {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("\"{}\" is a composite type", qn.name),
        )
        .with_hint("Use ALTER TYPE instead."));
    }

    // RENAME is a statement of its own in PostgreSQL's grammar, never one of a list of actions.
    let renames = |op: &AlterTableOperation| {
        matches!(
            op,
            AlterTableOperation::RenameTable { .. }
                | AlterTableOperation::RenameColumn { .. }
                | AlterTableOperation::RenameConstraint { .. }
        )
    };
    if at.operations.len() > 1
        && let Some(at_rename) = at.operations.iter().position(renames) {
            return Err(syntax_at(if at_rename == 0 { "," } else { "RENAME" }));
        }
    let standalone = at.operations.iter().any(|op| {
        matches!(
            op,
            AlterTableOperation::RenameTable { .. } | AlterTableOperation::OwnerTo { .. }
        )
    });
    if standalone && at.operations.len() > 1 {
        return Err(not_implemented(
            "combining this ALTER TABLE action with others",
        ));
    }

    if let Some(rel) = b.env.snapshot().relation(oid) {
        super::ddl_table::remember_identity_table(b, rel.namespace, &qn.name);
    }
    let mut ev = Evolving::load(b.env, oid, &qn.name);
    let mut cmds: Vec<AlterTableCmd> = Vec::new();
    let is_add = |op: &AlterTableOperation| {
        matches!(op, AlterTableOperation::AddColumn { .. } | AlterTableOperation::AddConstraint { .. })
    };
    let added = b.table_layout.take().unwrap_or_default().elements;
    let index_clauses = added.iter().flat_map(|e| &e.clauses).any(|c| !c.index_options.is_empty() || c.index_tablespace.is_some());
    if index_clauses && added.len() != at.operations.iter().filter(|op| is_add(op)).count() {
        return Err(not_implemented("ALTER TABLE ADD of an index constraint with options next to this other ADD"));
    }
    let mut added = added.into_iter();
    for op in &at.operations {
        if is_add(op) {
            ev.added = added.next();
        }
        match op {
            AlterTableOperation::RenameTable { table_name } => {
                let new_name = match table_name {
                    RenameTableNameKind::To(n) => rename_target(b, n)?,
                    RenameTableNameKind::As(_) => return Err(syntax_at("AS")),
                };
                return Ok(BoundStatement::Alter(Box::new(
                    AlterAction::RenameRelation {
                        rel: oid,
                        new_name,
                        keyword: AlterRelKeyword::Table,
                    },
                )));
            }
            AlterTableOperation::OwnerTo { new_owner } => {
                let new_owner = owner_oid(b, new_owner)?;
                return Ok(BoundStatement::Alter(Box::new(
                    AlterAction::RelationOwner {
                        rel: oid,
                        new_owner,
                        keyword: AlterRelKeyword::Table,
                    },
                )));
            }
            other => {
                if let Some(action) = disallowed_action(kind, other) {
                    // `lookup_target` calls every index an `Index`; the refusal names the real kind.
                    let kind = b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, k)| k);
                    return Err(errors::alter_action_not_supported(
                        action,
                        &qn.name,
                        kind_plural(kind),
                    ));
                }
                if b.env.snapshot().relation(oid).is_some_and(|r| r.of_type.is_some()) {
                    refuse_on_typed_table(b, other)?;
                }
                bind_op(b, &mut ev, other, &mut cmds)?;
            }
        }
    }
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands: cmds,
        only: at.only,
    })))
}

/// The columns of a typed table are the attributes of its type: they change through ALTER TYPE.
pub(super) fn refuse_on_typed_table(b: &Binder, op: &AlterTableOperation) -> Result<()> {
    let (message, pos) = match op {
        AlterTableOperation::AddColumn { .. } => ("cannot add column to typed table", None),
        AlterTableOperation::DropColumn { .. } => ("cannot drop column from typed table", None),
        AlterTableOperation::RenameColumn { .. } => ("cannot rename column of typed table", None),
        AlterTableOperation::AlterColumn { column_name, op: AlterColumnOperation::SetDataType { .. } } => {
            ("cannot alter column type of typed table", b.pos_span(column_name.span))
        }
        _ => return Ok(()),
    };
    Err(diag::with_position(PgError::new(SqlState::WRONG_OBJECT_TYPE, message), pos))
}
