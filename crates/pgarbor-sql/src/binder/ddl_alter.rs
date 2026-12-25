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
use pgarbor_catalog::ddl::alter_column::{ColumnAttribute, ReplicaIdentitySetting};
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, GeneratedSpec, IdentitySpec, SeqBound,
    SequenceOptions as CatSeqOpts, SerialKind,
};
use pgarbor_catalog::ddl::trigger::TriggerSelector;
use pgarbor_catalog::errors;
use pgarbor_catalog::ddl::statistics::relkind_not_supported_detail;
use pgarbor_catalog::model::{ConstraintKind, GeneratedKind, IdentityKind, ObjectAddress, RelKind, StoredExpr, TriggerEnabled};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::registry;
use pgarbor_types::cast::{apply_cast, cast_datum};
use pgarbor_types::catalog_data::{builtin_proc, CastContext, ImplModule, Volatility};
use pgarbor_types::context::{FuncCtx, TestSession, TypeEnv};
use pgarbor_types::io::output_opt;
use pgarbor_types::{oids, Datum, TypeId};
use sqlparser::parser::Parser;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::ast::{
    AlterColumnOperation, AlterIndexOperation, AlterTable, AlterTableOperation, ColumnDef,
    ColumnOption, ColumnOptionDef, DataType, DropBehavior as AstDropBehavior, Expr, GeneratedAs,
    FunctionArg, FunctionArgExpr, FunctionArguments, GeneratedExpressionMode, Ident, MySQLColumnPosition, ObjectName, ObjectNamePart, Owner,
    RenameTableNameKind, ReplicaIdentity, SequenceOptions as AstSeqOpt, SqlOption, Statement,
    UnaryOperator, Value,
};

use crate::diag::{self, ExprClause};
use crate::ext_stmt::{AttributeAction, AttributeChange};
use crate::extra_stmt::RelOptionAction;
use crate::ir::{
    AlterAction, AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundExpr, BoundStatement,
    CoercionForm, ExprKind, SqlValueOp,
};
use crate::names::QualName;
use crate::table_layout::{ConstraintAttrs, TableElement};

use super::inline_volatility::inlined_volatility;
use super::coerce::try_coerce;
use super::target_table::type_default;
use super::context::{Binder, BoundArg, ExprCtx};
use super::ddl_view::check_alter_view_check_option;
use super::ddl_constraint::{bind_column_constraint, bind_table_constraint, ConstraintTableCtx};
use super::ddl_table::{identity_option_list, mark_not_null, needs_inherited_not_null, place_constraint_clause};
use super::expr::bind_expr;
use super::rights::require_owner;
use super::ddl_table::reject_generated_refs;
use super::stored::{bind_alter_generated_expr, bind_ddl_column_default, bind_ddl_expr, bind_stored_default, bind_stored_expr, reject_regrole_constants, store_again, table_row_scope};
use super::types::{custom_type_pos, is_pseudo_type, resolve_data_type};

// ---------------------------------------------------------------------------------------------
// Evolving relation copy
// ---------------------------------------------------------------------------------------------

/// Placeholder name of a dropped column slot (never a valid identifier, so it cannot be referenced).
fn dropped_placeholder(attnum: i16) -> String {
    format!("........pg.dropped.{attnum}........")
}

/// Columns that exist on every table but cannot be altered or dropped (PG `SystemAttributeDefinition`).
/// Decode the item `parser::mark_alter_constraint` wrote.
fn alter_constraint_cmd(b: &mut Binder, marked: &Ident) -> Result<AlterTableCmd> {
    let (flags, name) = marked
        .value
        .strip_prefix(ALTER_CONSTRAINT_MARKER)
        .and_then(|rest| rest.split_once(':'))
        .ok_or_else(|| PgError::internal("malformed ALTER CONSTRAINT marker"))?;
    let mut flags = flags.chars().map(|c| match c {
        'y' => Some(true),
        'n' => Some(false),
        _ => None,
    });
    let mut next = || flags.next().flatten();
    let (deferrable, initially_deferred, enforced, inherit, quoted) = (next(), next(), next(), next(), next());
    let written = Ident { value: name.to_string(), quote_style: (quoted == Some(true)).then_some('"'), span: marked.span };
    Ok(AlterTableCmd::AlterConstraint { name: b.ident(&written), deferrable, initially_deferred, enforced, inherit })
}

fn is_system_column(name: &str) -> bool {
    matches!(
        name,
        "tableoid" | "xmin" | "cmin" | "xmax" | "cmax" | "ctid"
    )
}

/// One column of the in-memory copy of the relation. Index `i` holds attnum `i + 1`; dropped
/// columns keep their slot so that later attnums stay aligned with the catalog.
struct EvCol {
    name: String,
    type_id: TypeId,
    dropped: bool,
    not_null: bool,
    has_default: bool,
    identity: bool,
    generated: bool,
}

/// The relation as the sub-commands leave it so far.
struct Evolving {
    oid: Oid,
    rel_name: String,
    cols: Vec<EvCol>,
    /// What the AST lacks of the ADD subcommand being bound.
    added: Option<TableElement>,
}

impl Evolving {
    fn is_generated(&self, attnum: i16) -> bool {
        usize::try_from(attnum - 1).ok().and_then(|i| self.cols.get(i)).is_some_and(|c| c.generated)
    }

    fn load(env: &CatalogEnv, oid: Oid, rel_name: &str) -> Evolving {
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
    fn find(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| !c.dropped && c.name == name)
    }

    /// `(name, type)` of every slot in attnum order (dropped slots carry their placeholder).
    fn scope_cols(&self) -> Vec<(String, TypeId)> {
        self.cols
            .iter()
            .map(|c| (c.name.clone(), c.type_id))
            .collect()
    }

    fn constraint_ctx(&self, extra: Option<(String, TypeId)>) -> ConstraintTableCtx {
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
fn with_new_column(base: &[(String, TypeId)], name: &str, ty: TypeId) -> Vec<(String, TypeId)> {
    let mut out = base.to_vec();
    out.push((name.to_string(), ty));
    out
}

/// Run `f` with a synthetic table scope over `cols` (named `name`), popping it afterwards.
/// PostgreSQL has no query text when ALTER TABLE analyzes a default, a generation expression or a CHECK
/// constraint (`AddRelationNewConstraints`), so its errors carry no position.
fn without_position(mut e: PgError) -> PgError {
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

fn no_names(_attnum: i16) -> Option<String> {
    None
}

/// Name of column `attnum` (1-based) of a synthetic table scope built by [`with_table_scope`].
fn scope_col_name(cols: &[(String, TypeId)], attnum: i16) -> Option<String> {
    let idx = usize::try_from(attnum).ok()?.checked_sub(1)?;
    cols.get(idx).map(|(name, _)| name.clone())
}

/// Expression context for `ALTER COLUMN ... TYPE ... USING expr` (PG `EXPR_KIND_ALTER_COL_TRANSFORM`).
fn transform_ctx() -> ExprCtx {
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
fn qualify(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    let qn = b.qual(name)?;
    if let Some(cat) = &qn.catalog {
        if *cat != b.ctx.session.database {
            return Err(diag::cross_database_relation(&qn.display(), qn.pos));
        }
    }
    Ok(qn)
}

/// Target of `RENAME TO`: a bare name (a qualified target is a syntax error in PG).
fn rename_target(b: &mut Binder, name: &ObjectName) -> Result<String> {
    let qn = qualify(b, name)?;
    if qn.schema.is_some() {
        return Err(diag::syntax_error_near(".", None));
    }
    Ok(qn.name)
}

/// Owner role of `OWNER TO`.
fn owner_oid(b: &mut Binder, owner: &Owner) -> Result<Oid> {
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
fn lookup_target(b: &Binder, qn: &QualName) -> Result<Option<(Oid, RelKind)>> {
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
fn syntax_at(token: &str) -> PgError {
    if token.is_empty() {
        PgError::new(SqlState::SYNTAX_ERROR, "syntax error")
    } else {
        diag::syntax_error_near(token, None)
    }
}

/// PostgreSQL-valid or foreign syntax that PGArbor does not implement yet.
fn not_implemented(what: &str) -> PgError {
    PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("{what} is not supported by PGArbor yet"),
    )
}

/// `quote_ident` for the HINT `USING col::type`.
fn quote_ident(name: &str) -> String {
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
// Relation kinds and ATSimplePermissions
// ---------------------------------------------------------------------------------------------

/// `kind_plural` of PG `errdetail_relkind_not_supported`.
fn kind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Sequence => "sequences",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        _ => "tables",
    }
}

/// ALTER FOREIGN TABLE arrives as ALTER TABLE: give it its own keyword, and refuse other kinds of relation.
pub(super) fn require_foreign_table(env: &CatalogEnv, stmt: &mut BoundStatement) -> Result<()> {
    let (rel, keyword) = match stmt {
        BoundStatement::AlterTable(t) => (t.relation, &mut t.keyword),
        BoundStatement::Alter(action) => match action.as_mut() {
            AlterAction::RenameRelation { rel, keyword, .. }
            | AlterAction::SetRelationSchema { rel, keyword, .. }
            | AlterAction::RelationOwner { rel, keyword, .. } => (*rel, keyword),
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    let snap = env.snapshot();
    let relation = snap.relation(rel).ok_or_else(|| PgError::internal(format!("could not open relation with OID {rel}")))?;
    if relation.kind != RelKind::ForeignTable {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a foreign table", relation.name)));
    }
    *keyword = AlterRelKeyword::ForeignTable;
    Ok(())
}

fn is_keyword(name: &Ident, keyword: &str) -> bool {
    name.quote_style.is_none() && name.value.eq_ignore_ascii_case(keyword)
}

/// `ALL`, `USER` or a trigger name.
fn trigger_selector(b: &mut Binder, name: &Ident) -> TriggerSelector {
    if is_keyword(name, "ALL") {
        TriggerSelector::All
    } else if is_keyword(name, "USER") {
        TriggerSelector::User
    } else {
        TriggerSelector::Name(b.ident(name))
    }
}

/// The action word of a subcommand that is written as `VALIDATE CONSTRAINT "<marker>.."`.
fn marked_action_word(name: &str) -> &'static str {
    use crate::parser as p;
    if let Some(rest) = name.strip_prefix(p::CLUSTER_MARKER) {
        return if rest.is_empty() { "SET WITHOUT CLUSTER" } else { "CLUSTER ON" };
    }
    if let Some(rest) = name.strip_prefix(p::INHERIT_MARKER) {
        return if rest.starts_with('i') { "INHERIT" } else { "NO INHERIT" };
    }
    if let Some(rest) = name.strip_prefix(p::OF_TYPE_MARKER) {
        return if rest.is_empty() { "NOT OF" } else { "OF" };
    }
    for (marker, word) in [
        (ALTER_CONSTRAINT_MARKER, "ALTER CONSTRAINT"),
        (SET_ACCESS_METHOD_MARKER, "SET ACCESS METHOD"),
        (SET_TABLESPACE_MARKER, "SET TABLESPACE"),
        (p::WITHOUT_OIDS_MARKER, "SET WITHOUT OIDS"),
    ] {
        if name.starts_with(marker) {
            return word;
        }
    }
    "VALIDATE CONSTRAINT"
}

/// The same for `ALTER COLUMN c SET DEFAULT "<marker>"(..)`.
fn marked_column_action_word(name: &str) -> &'static str {
    use crate::parser as p;
    match name {
        p::SET_EXPRESSION_MARKER => "ALTER COLUMN ... SET EXPRESSION",
        p::DROP_EXPRESSION_MARKER | p::DROP_EXPRESSION_IF_EXISTS_MARKER => "ALTER COLUMN ... DROP EXPRESSION",
        p::DROP_IDENTITY_MARKER | p::DROP_IDENTITY_IF_EXISTS_MARKER => "ALTER COLUMN ... DROP IDENTITY",
        p::SET_STATISTICS_MARKER => "ALTER COLUMN ... SET STATISTICS",
        p::SET_STORAGE_MARKER => "ALTER COLUMN ... SET STORAGE",
        p::SET_COMPRESSION_MARKER => "ALTER COLUMN ... SET COMPRESSION",
        p::IDENTITY_ALTER_MARKER | p::SET_COLUMN_OPTIONS_MARKER => "ALTER COLUMN ... SET",
        p::RESET_COLUMN_OPTIONS_MARKER => "ALTER COLUMN ... RESET",
        _ => "ALTER COLUMN ... SET DEFAULT",
    }
}

/// The action word of PG `alter_table_type_to_string`, used in `ALTER action X cannot be performed`.
fn action_word(op: &AlterTableOperation) -> &'static str {
    match op {
        AlterTableOperation::AddColumn { .. } => "ADD COLUMN",
        AlterTableOperation::DropColumn { .. } => "DROP COLUMN",
        AlterTableOperation::RenameColumn { .. } => "RENAME COLUMN",
        AlterTableOperation::AddConstraint { .. } => "ADD CONSTRAINT",
        AlterTableOperation::DropConstraint { .. } => "DROP CONSTRAINT",
        AlterTableOperation::RenameConstraint { .. } => "RENAME CONSTRAINT",
        AlterTableOperation::ValidateConstraint { name } => marked_action_word(&name.value),
        AlterTableOperation::AlterColumn { op, .. } => match op {
            AlterColumnOperation::SetDataType { .. } => "ALTER COLUMN ... SET DATA TYPE",
            AlterColumnOperation::SetNotNull => "ALTER COLUMN ... SET NOT NULL",
            AlterColumnOperation::DropNotNull => "ALTER COLUMN ... DROP NOT NULL",
            AlterColumnOperation::SetDefault { value: Expr::Function(f) } => match f.name.0.first() {
                Some(ObjectNamePart::Identifier(id)) => marked_column_action_word(&id.value),
                _ => "ALTER COLUMN ... SET DEFAULT",
            },
            AlterColumnOperation::SetDefault { .. } | AlterColumnOperation::DropDefault => "ALTER COLUMN ... SET DEFAULT",
            AlterColumnOperation::AddGenerated { .. } => "ALTER COLUMN ... ADD IDENTITY",
        },
        AlterTableOperation::SetLogged => "SET LOGGED",
        AlterTableOperation::SetUnlogged => "SET UNLOGGED",
        AlterTableOperation::ReplicaIdentity { .. } => "REPLICA IDENTITY",
        AlterTableOperation::EnableRowLevelSecurity => "ENABLE ROW SECURITY",
        AlterTableOperation::DisableRowLevelSecurity => "DISABLE ROW SECURITY",
        AlterTableOperation::ForceRowLevelSecurity => "FORCE ROW SECURITY",
        AlterTableOperation::NoForceRowLevelSecurity => "NO FORCE ROW SECURITY",
        AlterTableOperation::SetOptionsParens { .. } => "SET",
        AlterTableOperation::EnableTrigger { name } if is_keyword(name, "ALL") => "ENABLE TRIGGER ALL",
        AlterTableOperation::EnableTrigger { name } if is_keyword(name, "USER") => "ENABLE TRIGGER USER",
        AlterTableOperation::EnableTrigger { .. } => "ENABLE TRIGGER",
        AlterTableOperation::DisableTrigger { name } if is_keyword(name, "ALL") => "DISABLE TRIGGER ALL",
        AlterTableOperation::DisableTrigger { name } if is_keyword(name, "USER") => "DISABLE TRIGGER USER",
        AlterTableOperation::DisableTrigger { .. } => "DISABLE TRIGGER",
        AlterTableOperation::EnableAlwaysTrigger { .. } => "ENABLE ALWAYS TRIGGER",
        AlterTableOperation::EnableReplicaTrigger { .. } => "ENABLE REPLICA TRIGGER",
        _ => "ALTER TABLE",
    }
}

/// `ATSimplePermissions`: the action word when `kind` does not support `op`, `None` when it does.
/// Renames and owner changes are allowed on every non-composite relation.
fn disallowed_action(kind: RelKind, op: &AlterTableOperation) -> Option<&'static str> {
    let moves = matches!(op, AlterTableOperation::ValidateConstraint { name } if name.value.starts_with(SET_TABLESPACE_MARKER));
    match kind {
        RelKind::MatView | RelKind::Index | RelKind::PartitionedIndex if moves => None,
        RelKind::Table | RelKind::PartitionedTable | RelKind::Toast => None,
        // The catalog decides which forms of ALTER COLUMN a foreign table takes.
        RelKind::ForeignTable if matches!(
            op,
            AlterTableOperation::AddColumn { .. }
                | AlterTableOperation::DropColumn { .. }
                | AlterTableOperation::AlterColumn { .. }
                | AlterTableOperation::RenameColumn { .. }
                | AlterTableOperation::AddConstraint { .. }
                | AlterTableOperation::DropConstraint { .. }
                | AlterTableOperation::ValidateConstraint { .. }
                | AlterTableOperation::RenameConstraint { .. }
                | AlterTableOperation::EnableTrigger { .. }
                | AlterTableOperation::DisableTrigger { .. }
                | AlterTableOperation::EnableAlwaysTrigger { .. }
                | AlterTableOperation::EnableReplicaTrigger { .. }
        ) => None,
        RelKind::View if matches!(
            op,
            AlterTableOperation::AlterColumn { op: AlterColumnOperation::SetDefault { .. } | AlterColumnOperation::DropDefault, .. }
        ) =>
        {
            None
        }
        RelKind::View | RelKind::MatView => match op {
            AlterTableOperation::RenameColumn { .. }
            | AlterTableOperation::RenameTable { .. }
            | AlterTableOperation::SetOptionsParens { .. }
            | AlterTableOperation::OwnerTo { .. } => None,
            _ => Some(action_word(op)),
        },
        _ => match op {
            AlterTableOperation::RenameTable { .. } | AlterTableOperation::OwnerTo { .. } => None,
            _ => Some(action_word(op)),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Literal helpers: sequence options, reloptions, constant folding
// ---------------------------------------------------------------------------------------------

/// PG `NumericOnly`: an integer literal, optionally signed.
fn int_literal(e: &Expr) -> Result<i64> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(text, _) => text.to_string().parse::<i64>().map_err(|_| {
                PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
            }),
            _ => Err(syntax_at("")),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => {
            let v = int_literal(expr)?;
            v.checked_neg().ok_or_else(|| {
                PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
            })
        }
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => int_literal(expr),
        _ => Err(syntax_at("")),
    }
}

/// Sequence options written on an identity column (`GENERATED ... AS IDENTITY (START WITH 10 ...)`).
fn seq_options(opts: &[AstSeqOpt]) -> Result<CatSeqOpts> {
    let mut out = CatSeqOpts::default();
    for o in opts {
        match o {
            AstSeqOpt::IncrementBy(e, _) => out.increment = Some(int_literal(e)?),
            AstSeqOpt::MinValue(None) => out.minvalue = Some(SeqBound::Default),
            AstSeqOpt::MinValue(Some(e)) => out.minvalue = Some(SeqBound::Value(int_literal(e)?)),
            AstSeqOpt::MaxValue(None) => out.maxvalue = Some(SeqBound::Default),
            AstSeqOpt::MaxValue(Some(e)) => out.maxvalue = Some(SeqBound::Value(int_literal(e)?)),
            AstSeqOpt::StartWith(e, _) => out.start = Some(int_literal(e)?),
            AstSeqOpt::Cache(e) => out.cache = Some(int_literal(e)?),
            AstSeqOpt::Cycle(flag) => out.cycle = Some(*flag),
        }
    }
    Ok(out)
}

/// Text of a reloption value (`fillfactor = 70`, `autovacuum = on`).
fn option_value_text(e: &Expr) -> Result<String> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(text, _) => Ok(text.to_string()),
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => Ok(s.clone()),
            Value::Boolean(flag) => Ok(if *flag {
                "true".to_string()
            } else {
                "false".to_string()
            }),
            _ => Err(syntax_at("")),
        },
        Expr::Identifier(id) => Ok(id.value.clone()),
        _ => Err(syntax_at("")),
    }
}

/// `SET (name = value, ...)` as `name=value` strings (the catalog's reloptions form).
fn reloption_strings(b: &mut Binder, opts: &[SqlOption]) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(opts.len());
    for o in opts {
        match o {
            SqlOption::KeyValue { key, value } => {
                let k = b.ident(key);
                let v = option_value_text(value)?;
                out.push(format!("{k}={v}"));
            }
            SqlOption::Ident(id) => {
                let k = b.ident(id);
                out.push(k);
            }
            _ => return Err(syntax_at("")),
        }
    }
    Ok(out)
}

fn is_builtin_callable(oid: Oid) -> bool {
    match builtin_proc(oid) {
        Some(p) => !matches!(p.module, ImplModule::External),
        None => false,
    }
}

fn fold_ctx<'x>(
    b: &'x Binder,
    ts: &'x TestSession,
    arg_types: &'x [TypeId],
    result: TypeId,
) -> FuncCtx<'x> {
    FuncCtx {
        env: b.env as &dyn TypeEnv,
        io: &b.ctx.io_config,
        session: ts,
        arg_types,
        result_type: result,
        collation: 0,
    }
}

fn fold_call(
    b: &Binder,
    ts: &TestSession,
    stable: bool,
    proc_oid: Oid,
    args: &[BoundExpr],
    result: TypeId,
) -> Result<Option<Datum>> {
    let mut vals: Vec<Datum> = Vec::with_capacity(args.len());
    let mut tys: Vec<TypeId> = Vec::with_capacity(args.len());
    for a in args {
        match fold_const(b, ts, stable, a)? {
            Some(v) => vals.push(v),
            None => return Ok(None),
        }
        tys.push(a.ty);
    }
    let ctx = fold_ctx(b, ts, &tys, result);
    Ok(Some(pgarbor_types::func::call(proc_oid, &vals, &ctx)?))
}

/// Whether a call of volatility `v` may be folded: immutable ones always, stable ones when the
/// caller evaluates at statement time (a partition bound is evaluated once, by DDL).
fn foldable(v: Volatility, stable: bool) -> bool {
    matches!(v, Volatility::Immutable) || (stable && matches!(v, Volatility::Stable))
}

/// Evaluates a partition bound expression at DDL time (PG `transformPartitionBoundValue` runs
/// `evaluate_expr`): constants, built-in functions and operators, including stable ones such as
/// `current_timestamp`, which see the statement's time. `None` when a row or a volatile call is needed.
pub(super) fn fold_bound_value(b: &Binder, e: &BoundExpr) -> Result<Option<Datum>> {
    let ts = TestSession { now: b.ctx.statement_timestamp, ..TestSession::default() };
    fold_const(b, &ts, true, e)
}

/// Evaluates a bound expression that needs no row, when it is built from constants, immutable
/// built-in functions and casts. `None` when it cannot be folded here (the default is then
/// evaluated per row by the executor).
fn fold_const(b: &Binder, ts: &TestSession, stable: bool, e: &BoundExpr) -> Result<Option<Datum>> {
    match &e.kind {
        ExprKind::Const(d) => Ok(Some(d.clone())),
        ExprKind::Cast(c) => {
            let v = match fold_const(b, ts, stable, &c.arg)? {
                Some(v) => v,
                None => return Ok(None),
            };
            if !c.plan.user_functions().is_empty() {
                return Ok(None);
            }
            let no_types: [TypeId; 0] = [];
            let ctx = fold_ctx(b, ts, &no_types, e.ty);
            Ok(Some(apply_cast(&c.plan, v, &ctx)?))
        }
        ExprKind::FuncCall(f) => {
            if !foldable(f.volatility, stable)
                || f.retset
                || !is_builtin_callable(f.func)
            {
                return Ok(None);
            }
            fold_call(b, ts, stable, f.func, &f.args, e.ty)
        }
        ExprKind::Op(o) => {
            if !foldable(o.op.volatility, stable) || !is_builtin_callable(o.op.proc)
            {
                return Ok(None);
            }
            fold_call(b, ts, stable, o.op.proc, &o.args, e.ty)
        }
        // A domain without constraints adds nothing to check (PG `DomainHasConstraints`), so its
        // value is still a constant missing value; a constrained one is rewritten per row.
        // The statement's time, cast to the value function's type (PG `ExecEvalSQLValueFunction`).
        ExprKind::SqlValue(
            SqlValueOp::CurrentDate
            | SqlValueOp::CurrentTime
            | SqlValueOp::CurrentTimestamp
            | SqlValueOp::LocalTime
            | SqlValueOp::LocalTimestamp,
        ) if stable => {
            let ctx = fold_ctx(b, ts, &[TypeId::TIMESTAMPTZ], e.ty);
            Ok(Some(cast_datum(Datum::TimestampTz(ts.now), TypeId::TIMESTAMPTZ, e.ty, CastContext::Explicit, &ctx)?))
        }
        ExprKind::CoerceToDomain(c) if !domain_has_constraints(b, c.domain) => fold_const(b, ts, stable, &c.arg),
        _ => Ok(None),
    }
}

/// Whether `domain`, or a domain it is built on, has NOT NULL or a CHECK. Anything that is not a
/// user domain counts as constrained.
pub(super) fn domain_has_constraints(b: &Binder, domain: Oid) -> bool {
    use pgarbor_catalog::model::TypeDef;
    let snap = b.env.snapshot();
    let mut cur = domain;
    for _ in 0..64 {
        let Some(obj) = snap.type_obj(cur) else { return true };
        let TypeDef::Domain { base, not_null, .. } = &obj.def else { return true };
        if *not_null || snap.domain_constraints(cur).iter().any(|c| c.kind == pgarbor_catalog::ConstraintKind::Check) {
            return true;
        }
        if !snap.type_obj(base.oid).is_some_and(|t| t.is_domain()) {
            return false;
        }
        cur = base.oid;
    }
    true
}

/// How the rows that exist get the value of an added column whose default is `default` (PG
/// `ATExecAddColumn`): the table is rewritten for a volatile default and for a domain with constraints, which
/// check NULL too; otherwise they read one missing value, which the executor computes when the binder cannot.
fn fill_existing_rows(b: &Binder, spec: &mut ColumnSpec, default: Option<&BoundExpr>) -> Result<()> {
    let ty = spec.type_id.oid;
    let constrained = registry::type_info(b.env, ty)?.is_domain() && domain_has_constraints(b, ty);
    if constrained || default.is_some_and(|d| d.volatility() == Volatility::Volatile) {
        spec.default_is_volatile = true;
        return Ok(());
    }
    let Some(default) = default else { return Ok(()) };
    let (fast, unknown) = fast_default_of(b, default)?;
    spec.fast_default = fast;
    spec.default_is_stable = unknown;
    Ok(())
}

/// `(fast_default, default_is_volatile)` for an ADD COLUMN default (PG stores a non-volatile
/// constant as the column's missing value; anything else is rewritten per row).
fn fast_default_of(b: &Binder, e: &BoundExpr) -> Result<(Option<String>, bool)> {
    if matches!(e.volatility(), Volatility::Volatile) {
        return Ok((None, true));
    }
    let ts = TestSession {
        now: b.ctx.statement_timestamp,
        ..TestSession::default()
    };
    match fold_const(b, &ts, false, e)? {
        None => Ok((None, true)),
        Some(Datum::Null) => Ok((None, false)),
        Some(d) => {
            let ctx = b.io_ctx();
            let text = output_opt(&ctx, e.ty, &d)?;
            Ok((text, false))
        }
    }
}


/// `serial`, `serial2/4/8`, `smallserial`, `bigserial` (arrive as custom type names).
fn serial_kind(dt: &DataType) -> Option<SerialKind> {
    if let DataType::Custom(name, mods) = dt {
        if !mods.is_empty() || name.0.len() != 1 {
            return None;
        }
        if let Some(ObjectNamePart::Identifier(id)) = name.0.first() {
            return match id.value.to_ascii_lowercase().as_str() {
                "serial" | "serial4" => Some(SerialKind::Int),
                "bigserial" | "serial8" => Some(SerialKind::Big),
                "smallserial" | "serial2" => Some(SerialKind::Small),
                _ => None,
            };
        }
    }
    None
}

/// Keyword that starts a column option, for the syntax error of a non-PG column option.
fn option_keyword(option: &ColumnOption) -> &'static str {
    match option {
        ColumnOption::Comment(_) => "COMMENT",
        ColumnOption::OnUpdate(_) => "ON",
        ColumnOption::CharacterSet(_) => "CHARACTER",
        ColumnOption::Materialized(_) => "MATERIALIZED",
        ColumnOption::Alias(_) => "ALIAS",
        ColumnOption::Invisible => "INVISIBLE",
        _ => "",
    }
}

/// Keyword of a MySQL/Hive/ClickHouse/Snowflake-only ALTER TABLE operation (for the 42601).
fn foreign_keyword(op: &AlterTableOperation) -> &'static str {
    match op {
        AlterTableOperation::ChangeColumn { .. } => "CHANGE",
        AlterTableOperation::ModifyColumn { .. } => "MODIFY",
        AlterTableOperation::ClusterBy { .. } => "CLUSTER",
        AlterTableOperation::Algorithm { .. } => "ALGORITHM",
        AlterTableOperation::Lock { .. } => "LOCK",
        AlterTableOperation::AutoIncrement { .. } => "AUTO_INCREMENT",
        AlterTableOperation::DropIndex { .. } => "INDEX",
        AlterTableOperation::DropPrimaryKey { .. } => "PRIMARY",
        AlterTableOperation::DropForeignKey { .. } => "FOREIGN",
        AlterTableOperation::SwapWith { .. } => "SWAP",
        _ => "",
    }
}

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
                let cname = match &od.name {
                    Some(id) => Some(b.ident(id)),
                    None => None,
                };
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
                        super::ddl_table::check_virtual_generated_type(b.env, &name, type_id.oid)?;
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

fn cmd_add_column(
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
    let options = take_column_options(&mut plain);
    let BoundColDef { mut spec, constraints } = bind_column_def(b, &plain, ev)?;
    spec.fdw_options = super::ddl_ext::option_changes(b, &options);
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
fn take_column_options(cd: &mut ColumnDef) -> Vec<crate::ext_stmt::OptionElem> {
    let mut options = Vec::new();
    cd.options.retain(|option| {
        let ColumnOption::Check(check) = &option.option else { return true };
        let Expr::Function(call) = check.expr.as_ref() else { return true };
        let marked = call.name.0.last().and_then(|p| p.as_ident()).is_some_and(|i| i.value == crate::added_column_options::MARKER);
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

fn cmd_drop_columns(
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

fn cmd_rename_column(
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
fn cmd_alter_column_type(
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
    if let Some(rowtype) = snap.relation(ev.oid).map(|r| r.rowtype).filter(|t| *t != 0) {
        if holds_rows_of(b.env, rt.id.oid, rowtype) {
            let name = b.type_name(TypeId::of(rowtype));
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("composite type {name} cannot be made a member of itself"),
            ));
        }
    }
    let new_ty = rt.id;
    // USING reads the rows as they are before the statement (PG transforms it in the preparation phase).
    let scope = Evolving::load(b.env, ev.oid, &ev.rel_name).scope_cols();
    let (collate, using) = split_type_collation(using);
    let new_collation = match &collate {
        Some(name) => Some(bind_collation(b, name, new_ty)?),
        None => None,
    };

    // The USING expression (bound against the table) or the implicit conversion of the old value.
    let using_bound: Option<BoundExpr> = match using {
        None => None,
        Some(e) => {
            if b.env.snapshot().inheritance_tree(ev.oid).len() > 1 {
                b.scratch.insert(super::scope::INHERITED_USING, String::new());
            }
            let bound = with_row_scope(b, &ev.rel_name, &scope, |b| {
                // The rewrite reads old rows under the new row type (PG refuses that at run time, 42804).
                b.scope_mut()?.row_type = None;
                let mut bound = bind_expr(b, e, transform_ctx())?;
                super::collation::assign_over_relation(b, ev.oid, &mut bound)?;
                Ok(bound)
            });
            b.scratch.remove(super::scope::INHERITED_USING);
            Some(bound?)
        }
    };
    let had_using = using.is_some();
    let generated = generated_kind(b, ev.oid, col);
    if generated == Some(GeneratedKind::Virtual) {
        super::ddl_table::check_virtual_generated_type(b.env, col, new_ty.oid)?;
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
        && coerced.as_ref().is_some_and(|e| !super::ddl_alter_rewrite::keeps_stored_value(b, e, attnum));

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

/// Separate the `COLLATE` name the parser folded into USING (`parser::ALTER_TYPE_COLLATE_MARKER`)
/// from the written USING expression.
fn split_type_collation(using: Option<&Expr>) -> (Option<ObjectName>, Option<&Expr>) {
    use sqlparser::ast::{FunctionArg, FunctionArgExpr, FunctionArguments};
    let Some(Expr::Function(f)) = using else { return (None, using) };
    let marked = f.name.0.len() == 1
        && f.name.0[0].as_ident().is_some_and(|i| i.value == crate::parser::ALTER_TYPE_COLLATE_MARKER);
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

fn cmd_alter_column(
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
            if let Some((marker, calls)) = marker_call(value) {
                if marker == crate::parser::IDENTITY_ALTER_MARKER {
                    return cmd_alter_identity(&col, &calls, out);
                }
            }
            if let Some((marker, args)) = marker_call(value) {
                let reset = marker == crate::parser::RESET_COLUMN_OPTIONS_MARKER;
                if reset || marker == crate::parser::SET_COLUMN_OPTIONS_MARKER {
                    let items = args.iter().map(|a| option_value_text(a)).collect::<Result<Vec<_>>>()?;
                    let attr = if reset { ColumnAttribute::ResetOptions(items) } else { ColumnAttribute::Options(items) };
                    out.push(AlterTableCmd::SetColumnAttribute { column: col.to_string(), attr });
                    return Ok(());
                }
            }
            if let Some((marker, arg)) = expression_marker(value) {
                return cmd_alter_expression(b, ev, idx, &col, marker, arg, out);
            }
            let ty = ev.cols[idx].type_id;
            let oid = ev.oid;
            let scope = ev.scope_cols();
            let (bound, stored) = with_table_scope(b, &ev.rel_name, &scope, |b| {
                bind_ddl_column_default(
                    b,
                    value,
                    ty,
                    Some(oid),
                    &col,
                    &mut Vec::new(),
                    &no_names,
                    true,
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
            if generated && using.as_ref().is_some_and(|e| split_type_collation(Some(e)).1.is_some()) {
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
            if ev.is_generated((idx + 1) as i16) && split_type_collation(using.as_ref()).1.is_some() {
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

/// A call `"name"(args...)` written by the parser as a marker (quoted name holding a NUL): the marker
/// name and its argument expressions.
fn marker_call(value: &Expr) -> Option<(&str, Vec<&Expr>)> {
    let Expr::Function(f) = value else {
        return None;
    };
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else {
        return None;
    };
    if id.quote_style != Some('"') {
        return None;
    }
    let args: Vec<&Expr> = match &f.args {
        FunctionArguments::List(list) => list
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Some((id.value.as_str(), args))
}

/// `ALTER COLUMN c SET GENERATED {ALWAYS | BY DEFAULT}`, `SET <sequence option>` and `RESTART [WITH n]`
/// (PG `ATExecSetIdentity`), as the item calls that `parser::identity_alter_at` writes. The kind (when
/// given) and the sequence options become one `SetIdentity` command; `RESTART` sets `restart`. The
/// catalog reports a column that is not an identity column (55000).
fn cmd_alter_identity(col: &str, calls: &[&Expr], out: &mut Vec<AlterTableCmd>) -> Result<()> {
    let mut kind = None;
    let mut options = CatSeqOpts::default();
    for call in calls {
        let Some((name, args)) = marker_call(call) else {
            return Err(syntax_at(""));
        };
        let key = name
            .strip_prefix(crate::parser::IDENTITY_OPTION_PREFIX)
            .ok_or_else(|| syntax_at(""))?;
        let arg = args.first().copied();
        match (key, arg) {
            ("always", None) => kind = Some(IdentityKind::Always),
            ("by default", None) => kind = Some(IdentityKind::ByDefault),
            ("increment", Some(e)) => options.increment = Some(int_literal(e)?),
            ("start", Some(e)) => options.start = Some(int_literal(e)?),
            ("minvalue", Some(e)) => options.minvalue = Some(SeqBound::Value(int_literal(e)?)),
            ("no minvalue", None) => options.minvalue = Some(SeqBound::Default),
            ("maxvalue", Some(e)) => options.maxvalue = Some(SeqBound::Value(int_literal(e)?)),
            ("no maxvalue", None) => options.maxvalue = Some(SeqBound::Default),
            ("cache", Some(e)) => options.cache = Some(int_literal(e)?),
            ("cycle", None) => options.cycle = Some(true),
            ("no cycle", None) => options.cycle = Some(false),
            ("restart", None) => options.restart = Some(None),
            ("restart", Some(e)) => options.restart = Some(Some(int_literal(e)?)),
            _ => return Err(syntax_at("")),
        }
    }
    out.push(AlterTableCmd::SetIdentity {
        column: col.to_string(),
        kind,
        options,
    });
    Ok(())
}

/// The call the parser writes for `ALTER COLUMN c SET EXPRESSION AS (e)` and
/// `ALTER COLUMN c DROP EXPRESSION [IF EXISTS]` (`parser::mark_expression_alters`): the marker name
/// and the first argument (the SET expression). `None` for any other `SET DEFAULT` value.
fn expression_marker(value: &Expr) -> Option<(&str, Option<&Expr>)> {
    let (marker, args) = marker_call(value)?;
    Some((marker, args.first().copied()))
}

/// `ALTER COLUMN c SET EXPRESSION AS (e)` and `DROP EXPRESSION [IF EXISTS]` on one column. The SET
/// expression is bound like a generation expression (see the `ColumnOption::Generated` arm above).
/// Whether the column is generated at all is checked by the catalog (`set_generation_expression`,
/// `drop_expression`).
fn cmd_alter_expression(
    b: &mut Binder,
    ev: &Evolving,
    idx: usize,
    col: &str,
    marker: &str,
    arg: Option<&Expr>,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    match (marker, arg) {
        (crate::parser::SET_STATISTICS_MARKER, Some(value)) => {
            // `SET STATISTICS n` (-1 = default); the catalog checks the range (22023 `statistics target .. is too low`).
            let n = int_literal(value)?;
            let target = i32::try_from(n).map_err(|_| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))?;
            out.push(AlterTableCmd::SetColumnAttribute { column: col.to_string(), attr: ColumnAttribute::Statistics(target) });
            Ok(())
        }
        (crate::parser::SET_STORAGE_MARKER, Some(value)) => {
            // `SET STORAGE mode`; the catalog rejects a non-PLAIN mode for a non-toastable type (0A000).
            let code = match option_value_text(value)?.as_str() {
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
        (crate::parser::SET_COMPRESSION_MARKER, Some(value)) => {
            let code = super::ddl_alter_other::compression_code(&option_value_text(value)?)?;
            out.push(AlterTableCmd::SetColumnAttribute { column: col.to_string(), attr: ColumnAttribute::Compression(code) });
            Ok(())
        }
        (crate::parser::SET_EXPRESSION_MARKER, Some(value)) => {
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
        (crate::parser::DROP_EXPRESSION_MARKER, None) => {
            out.push(AlterTableCmd::DropExpression { column: col.to_string(), missing_ok: false });
            Ok(())
        }
        (crate::parser::DROP_EXPRESSION_IF_EXISTS_MARKER, None) => {
            out.push(AlterTableCmd::DropExpression { column: col.to_string(), missing_ok: true });
            Ok(())
        }
        (crate::parser::DROP_IDENTITY_MARKER, None) => {
            out.push(AlterTableCmd::DropIdentity { column: col.to_string(), missing_ok: false });
            Ok(())
        }
        (crate::parser::DROP_IDENTITY_IF_EXISTS_MARKER, None) => {
            out.push(AlterTableCmd::DropIdentity { column: col.to_string(), missing_ok: true });
            Ok(())
        }
        _ => Err(syntax_at("EXPRESSION")),
    }
}

fn replica_setting(
    b: &mut Binder,
    ev: &Evolving,
    identity: &ReplicaIdentity,
) -> Result<ReplicaIdentitySetting> {
    Ok(match identity {
        ReplicaIdentity::Nothing => ReplicaIdentitySetting::Nothing,
        ReplicaIdentity::Full => ReplicaIdentitySetting::Full,
        ReplicaIdentity::Default => ReplicaIdentitySetting::Default,
        ReplicaIdentity::Index(id) => {
            let idx_name = b.ident(id);
            match b.env.lookup_class(None, &idx_name)? {
                Some(ClassRef::Index(oid)) | Some(ClassRef::SystemIndex(oid)) => {
                    ReplicaIdentitySetting::UsingIndex(oid)
                }
                _ => {
                    return Err(PgError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!(
                            "index \"{idx_name}\" for table \"{}\" does not exist",
                            ev.rel_name
                        ),
                    ));
                }
            }
        }
    })
}

/// One sub-command other than RENAME TO / OWNER TO (those are whole-statement actions).
fn bind_op(
    b: &mut Binder,
    ev: &mut Evolving,
    op: &AlterTableOperation,
    out: &mut Vec<AlterTableCmd>,
) -> Result<()> {
    match op {
        AlterTableOperation::AddColumn {
            if_not_exists,
            column_def,
            column_position,
            ..
        } => cmd_add_column(
            b,
            ev,
            column_def,
            *if_not_exists,
            column_position.as_ref(),
            out,
        ),
        AlterTableOperation::DropColumn {
            column_names,
            if_exists,
            drop_behavior,
            ..
        } => {
            let cascade = matches!(drop_behavior, Some(AstDropBehavior::Cascade));
            cmd_drop_columns(b, ev, column_names, cascade, *if_exists, out)
        }
        AlterTableOperation::RenameColumn {
            old_column_name,
            new_column_name,
        } => cmd_rename_column(b, ev, old_column_name, new_column_name, out),
        AlterTableOperation::AlterColumn { column_name, op } => {
            cmd_alter_column(b, ev, column_name, op, out)
        }
        AlterTableOperation::AddConstraint {
            constraint,
            not_valid,
        } => {
            // PG `transformTableConstraint`: a foreign table has no index constraints nor foreign keys.
            let foreign = b.env.snapshot().relation(ev.oid).is_some_and(|r| r.kind == RelKind::ForeignTable);
            let kind = match constraint {
                sqlparser::ast::TableConstraint::PrimaryKey(_) | sqlparser::ast::TableConstraint::PrimaryKeyUsingIndex(_) => {
                    Some("primary key")
                }
                sqlparser::ast::TableConstraint::Unique(_) | sqlparser::ast::TableConstraint::UniqueUsingIndex(_) => {
                    Some("unique")
                }
                _ => None,
            };
            if let (true, Some(kind)) = (foreign, kind) {
                let pos = ev.added.as_ref().and_then(|e| e.clauses.first()).map(|c| c.body_pos);
                let message = format!("{kind} constraints are not supported on foreign tables");
                return Err(diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message), pos));
            }
            let tctx = ev.constraint_ctx(None);
            let check = matches!(constraint, sqlparser::ast::TableConstraint::Check(_));
            let bound = bind_table_constraint(b, constraint, &tctx);
            let mut spec = bound.map_err(|e| if check { without_position(e) } else { e })?;
            place_constraint_clause(&mut spec, ev.added.as_ref().and_then(|e| e.clauses.first()));
            let written_not_valid =
                ev.added.as_ref().and_then(|e| e.clauses.first()).is_some_and(|c| c.attrs.not_valid);
            if *not_valid || written_not_valid {
                spec.not_valid = true;
            }
            out.push(AlterTableCmd::AddConstraint(spec));
            Ok(())
        }
        AlterTableOperation::DropConstraint {
            if_exists,
            name,
            drop_behavior,
        } => {
            let cname = b.ident(name);
            let cascade = matches!(drop_behavior, Some(AstDropBehavior::Cascade));
            out.push(AlterTableCmd::DropConstraint {
                name: cname,
                cascade,
                missing_ok: *if_exists,
            });
            Ok(())
        }
        AlterTableOperation::RenameConstraint { old_name, new_name } => {
            let old = b.ident(old_name);
            let new = b.ident(new_name);
            out.push(AlterTableCmd::RenameConstraint { old, new });
            Ok(())
        }
        AlterTableOperation::ValidateConstraint { name } if name.value.starts_with(ALTER_CONSTRAINT_MARKER) => {
            out.push(alter_constraint_cmd(b, name)?);
            Ok(())
        }
        AlterTableOperation::ValidateConstraint { name } if name.value.starts_with(SET_ACCESS_METHOD_MARKER) => {
            if out.iter().any(|c| matches!(c, AlterTableCmd::SetAccessMethod(_))) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "cannot have multiple SET ACCESS METHOD subcommands"));
            }
            let method = &name.value[SET_ACCESS_METHOD_MARKER.len()..];
            out.push(AlterTableCmd::SetAccessMethod((!method.is_empty()).then(|| method.to_string())));
            Ok(())
        }
        AlterTableOperation::ValidateConstraint { name } if name.value.starts_with(SET_TABLESPACE_MARKER) => {
            if out.iter().any(|c| matches!(c, AlterTableCmd::SetTablespace(_))) {
                return Err(multiple_set_tablespace());
            }
            out.push(AlterTableCmd::SetTablespace(name.value[SET_TABLESPACE_MARKER.len()..].to_string()));
            Ok(())
        }
        AlterTableOperation::ValidateConstraint { name } if name.value.starts_with(crate::parser::CLUSTER_MARKER) => {
            let mut written = name.value[crate::parser::CLUSTER_MARKER.len()..].chars();
            let quoted = written.next();
            let index = quoted.map(|q| Ident { value: written.as_str().to_string(), quote_style: (q == 'q').then_some('"'), span: name.span });
            out.push(cluster_command(b, ev.oid, &ev.rel_name, index.as_ref())?);
            Ok(())
        }
        AlterTableOperation::ValidateConstraint { name } if name.value.starts_with(crate::parser::INHERIT_MARKER) => {
            let mut written = name.value[crate::parser::INHERIT_MARKER.len()..].chars();
            let inherit = written.next() == Some('i');
            let parent = Parser::new(&PostgreSqlDialect {})
                .try_with_sql(written.as_str())
                .and_then(|mut p| p.parse_object_name(false))
                .map_err(|_| PgError::internal("could not parse the parent table name"))?;
            out.push(AlterTableCmd::Inherit { parent: inherit_parent(b, &parent)?, inherit });
            Ok(())
        }
        AlterTableOperation::ValidateConstraint { name } if name.value.starts_with(crate::parser::OF_TYPE_MARKER) => {
            let written = &name.value[crate::parser::OF_TYPE_MARKER.len()..];
            let of = if written.is_empty() {
                None
            } else {
                let ty = Parser::new(&PostgreSqlDialect {})
                    .try_with_sql(written)
                    .and_then(|mut p| p.parse_object_name(false))
                    .map_err(|_| PgError::internal("could not parse the type name"))?;
                let found = super::ddl_like::open_of_type(b, &ty, 1).map_err(|mut e| {
                    e.position = None;
                    e
                })?;
                Some(found.0)
            };
            out.push(AlterTableCmd::OfType(of));
            Ok(())
        }
        // Tables have no OIDs any more: there is nothing to remove.
        AlterTableOperation::ValidateConstraint { name } if name.value == crate::parser::WITHOUT_OIDS_MARKER => Ok(()),
        AlterTableOperation::ValidateConstraint { name } => {
            let cname = b.ident(name);
            out.push(AlterTableCmd::ValidateConstraint { name: cname });
            Ok(())
        }
        AlterTableOperation::SetOptionsParens { options } => {
            let set = reloption_strings(b, options)?;
            out.push(AlterTableCmd::SetOptions {
                set,
                reset: Vec::new(),
            });
            Ok(())
        }
        AlterTableOperation::SetTblProperties { table_properties } => {
            let set = reloption_strings(b, table_properties)?;
            out.push(AlterTableCmd::SetOptions {
                set,
                reset: Vec::new(),
            });
            Ok(())
        }
        AlterTableOperation::SetLogged => {
            out.push(AlterTableCmd::SetLogged(true));
            Ok(())
        }
        AlterTableOperation::SetUnlogged => {
            out.push(AlterTableCmd::SetLogged(false));
            Ok(())
        }
        AlterTableOperation::ReplicaIdentity { identity } => {
            let setting = replica_setting(b, ev, identity)?;
            out.push(AlterTableCmd::ReplicaIdentity(setting));
            Ok(())
        }
        AlterTableOperation::EnableRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: Some(true),
                force: None,
            });
            Ok(())
        }
        AlterTableOperation::DisableRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: Some(false),
                force: None,
            });
            Ok(())
        }
        AlterTableOperation::ForceRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: None,
                force: Some(true),
            });
            Ok(())
        }
        AlterTableOperation::NoForceRowLevelSecurity => {
            out.push(AlterTableCmd::RowSecurity {
                enable: None,
                force: Some(false),
            });
            Ok(())
        }
        // PostgreSQL-valid, not implemented: 0A000 naming the operation.
        AlterTableOperation::AttachPartition { .. } => Err(not_implemented("ATTACH PARTITION")),
        AlterTableOperation::DetachPartition { .. } => Err(not_implemented("DETACH PARTITION")),
        AlterTableOperation::EnableTrigger { name } => {
            let which = trigger_selector(b, name);
            out.push(AlterTableCmd::EnableTrigger { which, mode: TriggerEnabled::Origin });
            Ok(())
        }
        AlterTableOperation::DisableTrigger { name } => {
            let which = trigger_selector(b, name);
            out.push(AlterTableCmd::EnableTrigger { which, mode: TriggerEnabled::Disabled });
            Ok(())
        }
        AlterTableOperation::EnableAlwaysTrigger { name } | AlterTableOperation::EnableReplicaTrigger { name } => {
            let which = trigger_selector(b, name);
            if !matches!(which, TriggerSelector::Name(_)) {
                // Only a trigger name may follow these two.
                return Err(diag::syntax_error_near(&name.value, b.pos_span(name.span)));
            }
            let mode = match op {
                AlterTableOperation::EnableAlwaysTrigger { .. } => TriggerEnabled::Always,
                _ => TriggerEnabled::Replica,
            };
            out.push(AlterTableCmd::EnableTrigger { which, mode });
            Ok(())
        }
        AlterTableOperation::EnableRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Origin });
            Ok(())
        }
        AlterTableOperation::DisableRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Disabled });
            Ok(())
        }
        AlterTableOperation::EnableAlwaysRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Always });
            Ok(())
        }
        AlterTableOperation::EnableReplicaRule { name } => {
            out.push(AlterTableCmd::SetRuleEnabled { name: b.ident(name), mode: TriggerEnabled::Replica });
            Ok(())
        }
        AlterTableOperation::RenameTable { .. } | AlterTableOperation::OwnerTo { .. } => Err(
            PgError::internal("ddl_alter: whole-statement action reached the sub-command binder"),
        ),
        // MySQL / Hive / ClickHouse / Snowflake operations: not PostgreSQL syntax.
        _ => Err(syntax_at(foreign_keyword(op))),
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

/// `ALTER TYPE t {ADD | DROP | ALTER} ATTRIBUTE ..., ...`. PG looks `t` up as a relation and runs
/// the actions in passes (drops, then type changes, then additions); a type change is prepared
/// against the attributes that exist before the statement. CASCADE only matters for typed tables:
/// the executor carries the change on to them.
pub fn bind_alter_type_attributes(b: &mut Binder, name: &ObjectName, actions: &[AttributeAction]) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    // The type name resolves through its namespace first: an unknown schema is 3F000, not 42P01.
    if let Some(schema) = qn.schema_str() {
        b.env.explicit_namespace_oid(schema)?;
    }
    let (oid, kind) = match alter_target(b, &qn)? {
        Some(found) => found,
        None => return Err(errors::relation_does_not_exist(qn.schema_str(), &qn.name)),
    };
    if kind != RelKind::CompositeType {
        return Err(errors::not_a(&qn.name, "composite type"));
    }
    let mut ev = Evolving::load(b.env, oid, &qn.name);
    // PG prepares the actions in the order written. A type change looks up its column and type
    // before the typed tables are checked; a drop or an addition does not.
    let typed_tables = b.env.snapshot().typed_tables_of(oid);
    if !typed_tables.is_empty() {
        for action in actions {
            if let AttributeChange::AlterType { name, data_type, .. } = &action.kind {
                let column = b.ident(name);
                if ev.find(&column).is_none() {
                    return Err(errors::column_of_relation_does_not_exist(&column, &qn.name));
                }
                resolve_data_type(b, data_type, custom_type_pos(b, data_type))?;
            }
            check_typed_tables(b, oid, &qn.name, action.cascade)?;
        }
    }

    let mut retypes: Vec<AlterTableCmd> = Vec::new();
    for action in actions {
        let AttributeChange::AlterType { name, data_type, collation } = &action.kind else { continue };
        let column = b.ident(name);
        if ev.find(&column).is_none() {
            return Err(errors::column_of_relation_does_not_exist(&column, &qn.name));
        }
        let rt = resolve_data_type(b, data_type, custom_type_pos(b, data_type))?;
        if is_pseudo_type(rt.id.oid) {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("column \"{column}\" has pseudo-type {}", b.type_name(rt.id)),
            ));
        }
        let new_collation = match collation {
            Some(c) => Some(bind_collation(b, c, rt.id)?),
            None => None,
        };
        retypes.push(AlterTableCmd::AlterColumnType {
            column: column.clone(),
            new_type: rt.id,
            new_collation,
            new_ndims: rt.ndims,
            using: None,
            new_default: None,
            inheritor_defaults: Vec::new(),
            needs_rewrite: false,
        });
        // A typed table converts its rows and default like ALTER TABLE does.
        for &table in &typed_tables {
            let typed = Evolving::load(b.env, table, b.env.snapshot().relation(table).map_or("", |r| r.name.as_str()));
            let Some(idx) = typed.find(&column) else { continue };
            let mut own = Vec::new();
            cmd_alter_column_type(b, &typed, idx, &column, data_type, None, &mut own)?;
            for mut cmd in own {
                if let AlterTableCmd::AlterColumnType { new_collation: collation, .. } = &mut cmd {
                    *collation = new_collation;
                }
                retypes.push(AlterTableCmd::OnTypedTable { table, cmd: Box::new(cmd) });
            }
        }
    }

    let mut cmds: Vec<AlterTableCmd> = Vec::new();
    for action in actions {
        let AttributeChange::Drop { if_exists, name } = &action.kind else { continue };
        cmd_drop_columns(b, &mut ev, std::slice::from_ref(name), action.cascade, *if_exists, &mut cmds)?;
    }
    cmds.append(&mut retypes);
    for action in actions {
        let AttributeChange::Add { name, data_type, collation } = &action.kind else { continue };
        if serial_kind(data_type).is_some() {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("sequence cannot be owned by relation \"{}\"", qn.name),
            )
            .with_detail("This operation is not supported for composite types."));
        }
        let options = collation
            .iter()
            .map(|c| ColumnOptionDef { name: None, option: ColumnOption::Collation(c.clone()) })
            .collect();
        let def = ColumnDef { name: name.clone(), data_type: data_type.clone(), options };
        cmd_add_column(b, &mut ev, &def, false, None, &mut cmds)?;
    }

    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Type,
        commands: cmds,
        only: false,
    })))
}

/// ALTER TABLE ... ATTACH PARTITION.
pub fn bind_attach_partition(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    partition: &ObjectName,
    for_values: &sqlparser::ast::ForValues,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let Some((oid, kind)) = alter_target(b, &qn)? else {
        if if_exists {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            });
        }
        return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
    };
    // `lookup_target` reports every index as `Index`; the catalog knows the partitioned ones.
    let kind = match kind {
        RelKind::Index => b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, k)| k),
        other => other,
    };
    if kind == RelKind::PartitionedIndex {
        // ALTER TABLE accepts the index, but a partition of one has no bound (PG `transformPartitionCmd`).
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("\"{}\" is not a partitioned table", qn.name)));
    }
    if kind != RelKind::PartitionedTable {
        return Err(errors::alter_action_not_supported("ATTACH PARTITION", &qn.name, kind_plural(kind)));
    }
    let child = qualify(b, partition)?;
    let Some((child_oid, child_kind)) = lookup_target(b, &child)? else {
        return Err(b.env.missing_relation(child.schema_str(), &child.name));
    };
    match child_kind {
        RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable => {}
        RelKind::Index | RelKind::PartitionedIndex | RelKind::CompositeType => {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot open relation \"{}\"", child.name))
                .with_detail(format!("This operation is not supported for {}.", kind_plural(child_kind))));
        }
        other => return Err(errors::alter_action_not_supported("ATTACH PARTITION", &child.name, kind_plural(other))),
    }
    let parent = b
        .env
        .snapshot()
        .relation(oid)
        .cloned()
        .ok_or_else(|| PgError::internal("partitioned table vanished"))?;
    let after = super::ddl_partition::after_parent_name(b, partition);
    let of = super::ddl_partition::bind_partition_bound(b, &parent, for_values, after)?;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands: vec![AlterTableCmd::AttachPartition { child: child_oid, of: Box::new(of) }],
        only: false,
    })))
}

/// ALTER INDEX ... ATTACH PARTITION.
pub fn bind_attach_index_partition(b: &mut Binder, name: &ObjectName, partition: &ObjectName) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let Some((oid, kind)) = alter_target(b, &qn)? else {
        return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
    };
    // `lookup_target` reports every index as `Index`; the catalog knows the partitioned ones.
    let kind = match kind {
        RelKind::Index => b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, k)| k),
        other => other,
    };
    match kind {
        RelKind::PartitionedIndex => {}
        RelKind::Index => return Err(errors::alter_action_not_supported("ATTACH PARTITION", &qn.name, kind_plural(kind))),
        _ => return Err(errors::not_a(&qn.name, "index")),
    }
    let child = qualify(b, partition)?;
    let index = match lookup_target(b, &child)? {
        Some((index, RelKind::Index | RelKind::PartitionedIndex)) => index,
        Some(_) => {
            return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("\"{}\" is not an index", child.name)))
        }
        None => return Err(b.env.missing_relation(child.schema_str(), &child.name)),
    };
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Index,
        commands: vec![AlterTableCmd::AttachIndexPartition { index }],
        only: false,
    })))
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
    if at.operations.len() > 1 {
        if let Some(at_rename) = at.operations.iter().position(renames) {
            return Err(syntax_at(if at_rename == 0 { "," } else { "RENAME" }));
        }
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
fn refuse_on_typed_table(b: &Binder, op: &AlterTableOperation) -> Result<()> {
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

/// Position of the `AS` keyword that follows the view name in `ALTER VIEW v [(cols)] AS query`.
fn as_keyword_pos(b: &Binder, name: &ObjectName) -> Option<u32> {
    let first = match name.0.first() {
        Some(ObjectNamePart::Identifier(id)) => id,
        _ => return None,
    };
    let start = b.pos_span(first.span)?;
    let text = b.src.text();
    let chars: Vec<char> = text.chars().collect();
    let is_sep = |c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',' || c == ';';
    let mut i = (start as usize).checked_sub(1)?;
    // Skip the name token itself.
    while i < chars.len() && !is_sep(chars[i]) {
        i += 1;
    }
    while i < chars.len() {
        if is_sep(chars[i]) {
            i += 1;
            continue;
        }
        let word_start = i;
        while i < chars.len() && !is_sep(chars[i]) {
            i += 1;
        }
        let word: String = chars[word_start..i].iter().collect();
        if word.eq_ignore_ascii_case("AS") {
            return Some((word_start + 1) as u32);
        }
    }
    None
}

/// `Statement::AlterView`. sqlparser 0.63 only represents `ALTER VIEW v [(cols)] [WITH ..] AS query`,
/// which is not PostgreSQL grammar: PG reports the `AS` keyword as a syntax error. The ALTER VIEW
/// RENAME / OWNER / SET forms do not reach this function (see the contract break notes).
pub fn bind_alter_view(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::AlterView { name, .. } => {
            let pos = as_keyword_pos(b, name);
            Err(diag::syntax_error_near("AS", pos))
        }
        _ => Err(PgError::internal(
            "ddl_alter::bind_alter_view called with a non-ALTER VIEW statement",
        )),
    }
}

/// `ALTER INDEX r RENAME TO new_name` renames any relation but a composite type (PG
/// `RangeVarCallbackForAlterRelation`); only an index is renamed under the weaker lock.
fn rename_by_alter_index(name: &str, (rel, kind): (Oid, RelKind), new_name: String) -> Result<BoundStatement> {
    let keyword = match kind {
        RelKind::CompositeType => {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{name}\" is a composite type"))
                .with_hint("Use ALTER TYPE instead."))
        }
        RelKind::Index | RelKind::PartitionedIndex => AlterRelKeyword::Index,
        _ => AlterRelKeyword::Table,
    };
    let rename = AlterAction::RenameRelation { rel, new_name, keyword };
    Ok(BoundStatement::Alter(Box::new(match keyword {
        AlterRelKeyword::Index => rename,
        _ => AlterAction::Routine { tag: "ALTER INDEX", inner: Box::new(rename) },
    })))
}

/// `Statement::AlterIndex`: `ALTER INDEX i RENAME TO j` (the only form sqlparser represents).
pub fn bind_alter_index(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::AlterIndex { name, operation } => match operation {
            AlterIndexOperation::RenameIndex { index_name } => {
                let qn = qualify(b, name)?;
                let Some(target) = alter_target(b, &qn)? else {
                    return Err(b.env.missing_relation(qn.schema_str(), &qn.name));
                };
                let new_name = rename_target(b, index_name)?;
                rename_by_alter_index(&qn.name, target, new_name)
            }
        },
        _ => Err(PgError::internal(
            "ddl_alter::bind_alter_index called with a non-ALTER INDEX statement",
        )),
    }
}

/// `ExtraStatement::AlterIndexRename`: `ALTER INDEX IF EXISTS i RENAME TO j`. A missing index is a
/// NOTICE and a no-op; the error for a missing index carries no position, like PG's.
pub fn bind_alter_index_rename(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    new_name: &Ident,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let target = match alter_target(b, &qn)? {
        Some(target) => target,
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER INDEX".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let new_name = b.ident(new_name);
    rename_by_alter_index(&qn.name, target, new_name)
}

pub(super) fn system_relations_stay() -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "cannot move system relations, skipping all")
        .with_severity(pgarbor_common::Severity::Warning)
}

pub(super) fn multiple_set_tablespace() -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, "cannot have multiple SET TABLESPACE subcommands")
}

/// `ExtraStatement::AlterIndexColumnOptions`: `ALTER INDEX [IF EXISTS] i ALTER COLUMN c SET (..)` /
/// `RESET (..)`. PG checks the relation first, then refuses the subcommand for every index (SQLSTATE
/// 42809, detail by kind, "...for indexes." or "...for partitioned indexes."); the column is not looked up.
pub fn bind_alter_index_column_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    set: bool,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    match alter_target(b, &qn)? {
        Some((oid, kind @ (RelKind::Index | RelKind::PartitionedIndex))) => {
            let kind = b.env.snapshot().class_identity(oid).map_or(kind, |(_, _, kind)| kind);
            let verb = if set { "SET" } else { "RESET" };
            Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("ALTER action ALTER COLUMN ... {verb} cannot be performed on relation \"{}\"", qn.name),
            )
            .with_detail(relkind_not_supported_detail(kind)))
        }
        Some(_) => Err(errors::not_a(&qn.name, "index")),
        None if if_exists => Ok(BoundStatement::Noop {
            tag: "ALTER INDEX".to_string(),
            notices: vec![errors::kind_does_not_exist_skipping("relation", qn.schema_str(), &qn.name)],
        }),
        None => Err(errors::relation_does_not_exist(qn.schema_str(), &qn.name)),
    }
}

/// `ExtraStatement::AlterIndexColumnStatistics`.
pub fn bind_alter_index_column_statistics(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    column: &pgarbor_catalog::ddl::spec::IndexColumnSpec,
    target: i32,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let index = match alter_target(b, &qn)? {
        Some((oid, RelKind::Index)) | Some((oid, RelKind::PartitionedIndex)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "index")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER INDEX".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    Ok(BoundStatement::Alter(Box::new(AlterAction::IndexStatistics { index, column: column.clone(), target })))
}

/// `ExtraStatement::AlterIndex`: `ALTER INDEX [IF EXISTS] i SET (..) | RESET (..) | SET TABLESPACE t`,
/// comma-separated. PG applies the subcommands in order; the catalog takes one reset list and one set
/// list and applies the resets first, so a RESET after a SET in the same statement is 0A000 here.
pub fn bind_alter_index_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    actions: &[RelOptionAction],
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::Index)) | Some((oid, RelKind::PartitionedIndex)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "index")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER INDEX".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let mut set: Vec<String> = Vec::new();
    let mut tablespace: Option<String> = None;
    let mut reset: Vec<String> = Vec::new();
    for action in actions {
        match action {
            RelOptionAction::SetOptions(opts) => set.extend(opts.iter().cloned()),
            RelOptionAction::ResetOptions(names) => {
                if !set.is_empty() {
                    return Err(diag::unsupported_construct(
                        "ALTER INDEX ... RESET after SET in one statement",
                        None,
                    ));
                }
                reset.extend(names.iter().cloned());
            }
            RelOptionAction::SetTablespace(id) => {
                if tablespace.is_some() {
                    return Err(multiple_set_tablespace());
                }
                tablespace = Some(b.ident(id));
            }
        }
    }
    let Some(tablespace) = tablespace else {
        return Ok(BoundStatement::Alter(Box::new(AlterAction::IndexOptions { index: oid, set, reset })));
    };
    let mut commands = vec![AlterTableCmd::SetTablespace(tablespace)];
    if !(set.is_empty() && reset.is_empty()) {
        commands.push(AlterTableCmd::SetOptions { set, reset });
    }
    let keyword = AlterRelKeyword::Index;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable { relation: oid, keyword, commands, only: false })))
}

/// `ExtraStatement::AlterTableOptions`: `ALTER TABLE [IF EXISTS] t RESET (..)` (optionally followed by more
/// `SET (..)` / `RESET (..)` actions). The catalog applies resets before sets, so a RESET after a SET in
/// one statement is 0A000 here.
pub fn bind_alter_table_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    actions: &[RelOptionAction],
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::Table | RelKind::PartitionedTable | RelKind::View | RelKind::MatView | RelKind::Index)) => oid,
        Some((_, kind)) => {
            let action = if matches!(actions.first(), Some(RelOptionAction::SetOptions(_))) { "SET" } else { "RESET" };
            return Err(errors::alter_action_not_supported(action, &qn.name, kind_plural(kind)));
        }
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let mut set: Vec<String> = Vec::new();
    let mut reset: Vec<String> = Vec::new();
    for action in actions {
        match action {
            RelOptionAction::SetOptions(opts) => set.extend(opts.iter().cloned()),
            RelOptionAction::ResetOptions(names) => {
                if !set.is_empty() {
                    return Err(diag::unsupported_construct("ALTER TABLE ... RESET after SET in one statement", None));
                }
                reset.extend(names.iter().cloned());
            }
            RelOptionAction::SetTablespace(_) => return Err(diag::syntax_error_near("TABLESPACE", None)),
        }
    }
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands: vec![AlterTableCmd::SetOptions { set, reset }],
        only: false,
    })))
}

/// PG `check_index_is_clusterable`: an index can only order its table if its access method can, it
/// covers every row and it is valid.
pub(crate) fn check_index_is_clusterable(snap: &pgarbor_catalog::snapshot::CatalogSnapshot, index: Oid) -> Result<()> {
    let Some(index) = snap.index(index) else { return Ok(()) };
    let reason = if !index.method.can_cluster() {
        format!("cannot cluster on index \"{}\" because access method does not support clustering", index.name)
    } else if index.predicate.is_some() {
        format!("cannot cluster on partial index \"{}\"", index.name)
    } else if !index.valid {
        format!("cannot cluster on invalid index \"{}\"", index.name)
    } else {
        return Ok(());
    };
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, reason))
}

/// The command of `CLUSTER ON index` (`Some`) or `SET WITHOUT CLUSTER` on the table `rel`. The index
/// name is looked up in the table's namespace; a partitioned table takes no cluster mark.
fn cluster_command(b: &mut Binder, rel: Oid, rel_name: &str, index: Option<&Ident>) -> Result<AlterTableCmd> {
    let namespace = b.env.snapshot().relation(rel).map(|r| r.namespace);
    let target = match index {
        None => None,
        Some(id) => {
            let idx_name = b.ident(id);
            let class = namespace.and_then(|ns| b.env.lookup_class_in_namespace(ns, &idx_name));
            let Some(class) = class else {
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("index \"{idx_name}\" for table \"{rel_name}\" does not exist"),
                ));
            };
            match class {
                ClassRef::Index(i) if b.env.snapshot().index(i).is_some_and(|x| x.table == rel) => {
                    check_index_is_clusterable(b.env.snapshot(), i)?;
                    Some(i)
                }
                ClassRef::Index(_) | ClassRef::SystemIndex(_) => {
                    return Err(PgError::new(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("\"{idx_name}\" is not an index for table \"{rel_name}\""),
                    ))
                }
                _ => return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{idx_name}\" is not an index"))),
            }
        }
    };
    if b.env.snapshot().relation(rel).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot mark index clustered in partitioned table"));
    }
    Ok(AlterTableCmd::ClusterOn { index: target })
}

/// `ExtraStatement::AlterTableCluster`: `ALTER TABLE [IF EXISTS] t CLUSTER ON idx` / `SET WITHOUT CLUSTER`.
/// The index is looked up in the table's namespace and must index this table (tablecmds.c
/// `ATExecClusterOn`: 42704 `index "i" for table "t" does not exist`).
pub fn bind_alter_table_cluster(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    index: Option<&Ident>,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "table or materialized view")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let command = cluster_command(b, oid, &qn.name, index)?;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands: vec![command],
        only: false,
    })))
}

/// `ExtraStatement::AlterTableInherit`: `ALTER TABLE [IF EXISTS] t [NO] INHERIT parent`. The catalog
/// makes every compatibility check.
pub fn bind_alter_table_inherit(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    parent: &ObjectName,
    inherit: bool,
) -> Result<BoundStatement> {
    single_command(b, if_exists, name, |b| Ok(AlterTableCmd::Inherit { parent: inherit_parent(b, parent)?, inherit }))
}

/// `ExtraStatement::AlterTableOf`: `ALTER TABLE [IF EXISTS] t OF type` / `NOT OF`. The catalog makes every check
/// after the lookup of the type.
pub fn bind_alter_table_of(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    of_type: Option<&ObjectName>,
) -> Result<BoundStatement> {
    single_command(b, if_exists, name, |b| {
        let named = |t: &ObjectName| super::types::resolve_data_type(b, &DataType::Custom(t.clone(), Vec::new()), None);
        Ok(AlterTableCmd::OfType(of_type.map(named).transpose()?.map(|t| t.id.oid)))
    })
}

/// `ALTER TABLE [IF EXISTS] name <command>`.
fn single_command(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    command: impl FnOnce(&mut Binder) -> Result<AlterTableCmd>,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let relation = match alter_target(b, &qn)? {
        Some((oid, _)) => oid,
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let commands = vec![command(b)?];
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable { relation, keyword: AlterRelKeyword::Table, commands, only: false })))
}

fn inherit_parent(b: &mut Binder, parent: &ObjectName) -> Result<Oid> {
    let pn = qualify(b, parent)?;
    match lookup_target(b, &pn)? {
        Some((p, _)) => Ok(p),
        None => Err(b.env.missing_relation(pn.schema_str(), &pn.name)),
    }
}

/// The CHECK that a concurrent detach leaves on the former partition, repeating its partition
/// constraint (PG `DetachAddConstraintIfNeeded`).
fn detached_bound_check(b: &mut Binder, parent: Oid, child: Oid) -> Result<Vec<AlterTableCmd>> {
    let snap = b.env.snapshot();
    if snap.relation(parent).and_then(|r| r.partition_key.as_ref()).is_some_and(|k| k.strategy == b'h') {
        // PG adds none: it would name the partitioned table by its OID.
        return Ok(Vec::new());
    }
    let Some((namespace, name, _)) = snap.class_identity(child) else { return Ok(Vec::new()) };
    let Some(schema) = snap.namespace(namespace).map(|n| n.name.clone()) else { return Ok(Vec::new()) };
    let quoted = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let table = format!("{}.{}", quoted(&schema), quoted(name));
    let Some(def) = pgarbor_catalog::partition::detached_constraint_def(b.env, child)? else { return Ok(Vec::new()) };
    let parsed = crate::parser::parse(&format!("ALTER TABLE {table} ADD CHECK ({def})"))?;
    let Some(crate::parser::Parsed::Ast(statement)) = parsed.into_iter().next().map(|r| r.parsed) else {
        return Err(PgError::internal("partition constraint did not parse"));
    };
    let Statement::AlterTable(at) = *statement else {
        return Err(PgError::internal("partition constraint did not parse"));
    };
    let BoundStatement::AlterTable(bound) = bind_alter_table(b, &at)? else {
        return Err(PgError::internal("partition constraint did not bind"));
    };
    let mut commands = Vec::with_capacity(bound.commands.len());
    for cmd in bound.commands {
        if let AlterTableCmd::AddConstraint(spec) = &cmd {
            if let pgarbor_catalog::ddl::spec::ConstraintSpecKind::Check { expr, .. } = &spec.kind {
                if implied_by_constraints(b, child, expr)? {
                    continue;
                }
            }
        }
        commands.push(AlterTableCmd::OnTypedTable { table: child, cmd: Box::new(cmd) });
    }
    Ok(commands)
}

/// Whether the validated CHECK and NOT NULL constraints of `table` already say what `check` says (PG
/// `PartConstraintImpliedByRelConstraint`).
fn implied_by_constraints(b: &mut Binder, table: Oid, check: &StoredExpr) -> Result<bool> {
    let env = b.env;
    let snap = env.snapshot();
    let constraints = snap.constraints_of(table);
    let checks = constraints.iter().filter(|c| c.validated && c.enforced).filter_map(|c| c.check.clone());
    let mut known: Vec<StoredExpr> = checks.collect();
    if let Some(rel) = snap.relation(table) {
        let unproven = |attnum: i16| {
            constraints.iter().any(|c| c.kind == ConstraintKind::NotNull && !c.validated && c.columns.contains(&attnum))
        };
        for column in rel.columns.iter().filter(|c| c.not_null && !c.dropped && !unproven(c.attnum)) {
            known.push(StoredExpr::new(format!("{} IS NOT NULL", pgarbor_types::text::format::quote_identifier(&column.name)?)));
        }
    }
    let mut quals = Vec::with_capacity(known.len());
    for stored in &known {
        quals.push(super::stored::bind_stored_expr(b, stored, table, ExprCtx::check())?);
    }
    let needed = super::stored::bind_stored_expr(b, check, table, ExprCtx::check())?;
    Ok(crate::predicate::weakly_implied_by(&quals, &needed))
}

/// `ExtraStatement::DetachPartition`.
pub fn bind_detach_partition(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    partition: &ObjectName,
    mode: crate::ir::DetachMode,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, _)) => oid,
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER TABLE".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    if let Some((_, name, kind)) = b.env.snapshot().class_identity(oid) {
        if kind != RelKind::PartitionedTable {
            let action = match mode {
                crate::ir::DetachMode::Finalize => "DETACH PARTITION ... FINALIZE",
                _ => "DETACH PARTITION",
            };
            return Err(errors::alter_action_not_supported(action, name, kind_plural(kind)));
        }
    }
    let pn = qualify(b, partition)?;
    let child = match lookup_target(b, &pn)? {
        Some((p, _)) => p,
        None => return Err(b.env.missing_relation(pn.schema_str(), &pn.name)),
    };
    let mut commands = vec![AlterTableCmd::DetachPartition { partition: child, mode }];
    let is_partition = b.env.snapshot().relation(child).and_then(|r| r.partition_of.as_ref()).is_some_and(|(p, _)| *p == oid);
    if mode == crate::ir::DetachMode::Concurrently && is_partition {
        commands.extend(detached_bound_check(b, oid, child)?);
    }
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::Table,
        commands,
        only: false,
    })))
}

/// `ExtraStatement::AlterView`: `ALTER VIEW [IF EXISTS] v SET (..) | RESET (..)`, comma-separated.
/// `SET (check_option = ..)` requires an automatically updatable view (checked by
/// `ddl_view::check_alter_view_check_option`, before the catalog applies the change).
pub fn bind_alter_view_options(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    actions: &[RelOptionAction],
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::View)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "view")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER VIEW".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let mut set: Vec<String> = Vec::new();
    let mut reset: Vec<String> = Vec::new();
    for action in actions {
        match action {
            RelOptionAction::SetOptions(opts) => set.extend(opts.iter().cloned()),
            RelOptionAction::ResetOptions(names) => {
                if !set.is_empty() {
                    return Err(diag::unsupported_construct(
                        "ALTER VIEW ... RESET after SET in one statement",
                        None,
                    ));
                }
                reset.extend(names.iter().cloned());
            }
            RelOptionAction::SetTablespace(_) => {
                return Err(errors::alter_action_not_supported("SET TABLESPACE", &qn.name, kind_plural(RelKind::View)));
            }
        }
    }
    check_alter_view_check_option(b, oid, &set)?;
    Ok(BoundStatement::Alter(Box::new(AlterAction::ViewOptions { view: oid, set, reset })))
}

/// `ExtraStatement::AlterViewColumnDefault`: `ALTER VIEW [IF EXISTS] v ALTER [COLUMN] c SET DEFAULT e`
/// or `DROP DEFAULT`. The column is bound exactly like `ALTER TABLE ... ALTER COLUMN c SET DEFAULT`
/// (`cmd_alter_column`), and the command list runs through the same `AlterTableCmd::SetDefault`
/// catalog call, tagged `ALTER VIEW`. A non-view relation is 42809 `"x" is not a view`.
pub fn bind_alter_view_column_default(
    b: &mut Binder,
    if_exists: bool,
    name: &ObjectName,
    column: &Ident,
    default: Option<&Expr>,
) -> Result<BoundStatement> {
    let qn = qualify(b, name)?;
    let oid = match alter_target(b, &qn)? {
        Some((oid, RelKind::View)) => oid,
        Some(_) => return Err(errors::not_a(&qn.name, "view")),
        None if if_exists => {
            return Ok(BoundStatement::Noop {
                tag: "ALTER VIEW".to_string(),
                notices: vec![errors::kind_does_not_exist_skipping("relation", None, &qn.name)],
            })
        }
        None => return Err(b.env.missing_relation(qn.schema_str(), &qn.name)),
    };
    let op = match default {
        Some(value) => AlterColumnOperation::SetDefault { value: value.clone() },
        None => AlterColumnOperation::DropDefault,
    };
    let mut ev = Evolving::load(b.env, oid, &qn.name);
    let mut commands: Vec<AlterTableCmd> = Vec::new();
    cmd_alter_column(b, &mut ev, column, &op, &mut commands)?;
    Ok(BoundStatement::AlterTable(Box::new(BoundAlterTable {
        relation: oid,
        keyword: AlterRelKeyword::View,
        commands,
        only: false,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_ident_keeps_simple_names_and_quotes_the_rest() {
        assert_eq!(quote_ident("a"), "a");
        assert_eq!(quote_ident("col_2"), "col_2");
        assert_eq!(quote_ident("Mixed"), "\"Mixed\"");
        assert_eq!(quote_ident("a b"), "\"a b\"");
        assert_eq!(quote_ident("q\"x"), "\"q\"\"x\"");
        assert_eq!(quote_ident(""), "\"\"");
    }

    #[test]
    fn serial_pseudo_names_map_to_kinds() {
        let big = DataType::Custom(ObjectName::from(vec![Ident::new("bigserial")]), vec![]);
        assert_eq!(serial_kind(&big), Some(SerialKind::Big));
        let small = DataType::Custom(ObjectName::from(vec![Ident::new("SERIAL2")]), vec![]);
        assert_eq!(serial_kind(&small), Some(SerialKind::Small));
        let other = DataType::Custom(ObjectName::from(vec![Ident::new("mood")]), vec![]);
        assert_eq!(serial_kind(&other), None);
    }

    #[test]
    fn relkind_permissions_follow_atsimplepermissions() {
        let logged = AlterTableOperation::SetLogged;
        assert_eq!(disallowed_action(RelKind::Table, &logged), None);
        assert_eq!(
            disallowed_action(RelKind::Sequence, &logged),
            Some("SET LOGGED")
        );
        assert_eq!(
            disallowed_action(RelKind::View, &logged),
            Some("SET LOGGED")
        );
        let rename_col = AlterTableOperation::RenameColumn {
            old_column_name: Ident::new("a"),
            new_column_name: Ident::new("b"),
        };
        assert_eq!(disallowed_action(RelKind::View, &rename_col), None);
        assert_eq!(
            disallowed_action(RelKind::Index, &rename_col),
            Some("RENAME COLUMN")
        );
    }

    #[test]
    fn dropped_placeholders_are_not_identifiers() {
        let p = dropped_placeholder(3);
        assert!(p.starts_with('.'));
        assert!(!is_system_column(&p));
        assert!(is_system_column("ctid"));
        assert!(!is_system_column("ctid2"));
    }
}
