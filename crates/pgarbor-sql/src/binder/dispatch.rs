//! Statement dispatch: `bind_statement` and the family routing table (SQL-04).
//!
//! ## `bind_statement(stmt, ctx)`
//! 1. `Binder::new(ctx, &stmt.source)`.
//! 2. `classify::check_supported(&stmt.parsed, first_token, Some(stmt.pos))` -> family (errors:
//!    0A000 for recognized-unsupported, 42601 for foreign syntax; normally already raised at parse
//!    time, repeated here for statements constructed by other paths such as re-binding view text).
//! 3. Route by `StmtFamily` / `Statement` variant to the owning module (table below) via
//!    [`bind_inner_statement`].
//! 4. `params::finalize(&mut binder)` -> `param_types` (42P18 if unresolved).
//! 5. Return `BindOutput { statement, param_types, notices: binder.notices }`.
//!
//! A `Statement::Query` with no rows to return and `INTO` is `CreateTableAs` (`SELECT .. INTO t`).
//!
//! ## Routing table
//! | statement | function |
//! |---|---|
//! | `Query` (and `SELECT INTO`) | `select::bind_query_statement` |
//! | `Insert` | `insert::bind_insert` |
//! | `Update` / `Delete` | `update_delete::bind_update` / `bind_delete` |
//! | `CreateTable` (incl. `AS query`, `LIKE`, `PARTITION BY`: 0A000) | `ddl_table::bind_create_table` |
//! | `CreateIndex` | `ddl_index::bind_create_index` |
//! | `CreateView`, extra `RefreshMaterializedView` | `ddl_view::bind_create_view` / `bind_refresh_matview` |
//! | `CreateSchema`/`CreateSequence`/`CreateType`/`CreateDomain`/`CreateRole`/`CreateUser`/`CreateDatabase` | `ddl_objects::*` |
//! | `CreateFunction`/`CreateProcedure`, `Call`, extra `Do` | `ddl_function::*` |
//! | `AlterTable` | `ddl_alter::bind_alter_table`; `AlterView`/`AlterIndex` -> `bind_alter_view`/`bind_alter_index` |
//! | `AlterSchema`/`AlterFunction`/`AlterType`/`AlterRole`/`AlterUser`, extras `AlterSequence`/`AlterDomain`/`AlterDatabase`/`AlterMaterializedView` | `ddl_alter_other::*` |
//! | `Drop`/`DropFunction`/`DropDomain`/`DropProcedure`, `Truncate`, `Comment`, extra `DropOwned`/`ReassignOwned` | `ddl_drop::*` |
//! | `Grant`/`Revoke` | `ddl_grant::bind_grant` |
//! | `StartTransaction`/`Commit`/`Rollback`/`Savepoint`/`ReleaseSavepoint`, `Set`/`Reset`, `ShowVariable`, `Discard`, extra `SetConstraints` | `utility_session::*` |
//! | `Prepare`/`Execute`/`Deallocate`/`Explain`/`LISTEN`/`UNLISTEN`/`NOTIFY`/`Lock`/`Vacuum`/`Analyze`, extras `Reindex`/`Cluster`/`Checkpoint` | `utility::*` |
//! | `Copy` | `copy::bind_copy` |
//!
//! `BEGIN`/`COMMIT`/`ROLLBACK`/`SAVEPOINT` and friends are bound WITHOUT touching the catalog
//! (the session must be able to run them in a failed transaction).
//!
//! [`bind_inner_statement`] is also used by `EXPLAIN`, `PREPARE`, data-modifying CTEs and
//! `CREATE TABLE AS` for their nested statement; `top_level` is false there.
//!
//! ## Implementation notes
//! * Every `Handled` family of `classify` has an arm. A statement that reaches the wildcard arm is
//!   either not PostgreSQL (42601), recognized but unimplemented (0A000), or a Handled family the
//!   table forgot (XX000 `statement not routed: ...`). Never a silent fallback.
//! * Statements nested under `top_level == false` may not be transaction-control statements (PG's
//!   `PreparableStmt` / `ExplainableStmt` grammar has no room for them): 42601.
//! * `PREPARE` needs the raw text of the statement (`pg_prepared_statements.statement`). It is kept in
//!   `Binder::scratch` by [`bind_statement`] under [`STMT_TEXT_KEY`].

use pgarbor_common::{PgError, Result};
use sqlparser::ast::Statement;

use super::context::{BindContext, BindOutput, Binder};
use super::{
    copy, ddl_alter, ddl_alter_other, ddl_drop, ddl_function, ddl_grant, ddl_index, ddl_objects, ddl_table,
    ddl_view, insert, merge, params, select, update_delete, utility, utility_session,
};
use crate::classify::{self, StmtClass, StmtFamily};
use crate::diag;
use crate::extra_stmt::ExtraStatement;
use crate::ir::BoundStatement;
use crate::parser::{
    grant_routine_text, is_drop_domain_text, is_drop_routine_text, Parsed, RawStatement,
};

/// Key under which [`bind_statement`] stores the statement text in `Binder::scratch` (read by PREPARE).
const STMT_TEXT_KEY: &str = "statement text";

/// `Binder::scratch` key set for `EXPLAIN` by [`bind_statement`]: the 1-based character position of the
/// first token after the EXPLAIN option header (decimal text). sqlparser gives some inner statements
/// (e.g. `DROP`) no span, so `utility::bind_explain` reads the position from here for its 42601.
pub(super) const EXPLAIN_BODY_POS_KEY: &str = "explain body pos";

/// `Binder::scratch` key set for a GRANT/REVOKE whose object keyword is `ROUTINE` (`"routine"`) or
/// `ALL ROUTINES | PROCEDURES IN SCHEMA` (`"all routines"`, `"all procedures"`); the parser rewrites them to the
/// sqlparser FUNCTION forms
/// (`parser::routine_grant_as_function`). Read by `ddl_grant::resolve_objects`.
/// Set for `DROP FOREIGN TABLE`, which arrives as DROP TABLE.
pub(super) const DROP_FOREIGN_TABLE_KEY: &str = "drop foreign table";
pub(super) const GRANT_ROUTINE_KEY: &str = "grant routine";
/// The routines after the first of `GRANT|REVOKE .. ON FUNCTION f, g ..`, each in a GRANT of its own.
pub(super) const GRANT_FURTHER_ROUTINES_KEY: &str = "grant further routines";

/// `Binder::scratch` key set for `DROP ROUTINE` (the parser turns it into `Statement::DropFunction`, see
/// `parser::drop_routine_as_function`); the name then resolves to a function or a procedure (PG
/// `OBJECT_ROUTINE`). Read by `ddl_drop::bind_drop`.
pub(super) const DROP_ROUTINE_KEY: &str = "drop routine";

/// `Binder::scratch` key set for a multi-name `DROP DOMAIN` (the parser turns it into `Statement::Drop` with
/// `DROP TYPE`, see `parser::drop_domain_list_as_type`). Read by `ddl_drop::bind_drop`.
pub(super) const DROP_DOMAIN_KEY: &str = "drop domain";

/// Bind one statement (module docs).
pub fn bind_statement(stmt: &RawStatement, ctx: &BindContext) -> Result<BindOutput> {
    bind_statement_keeping(stmt, ctx, &mut Vec::new())
}

/// [`bind_statement`] that leaves in `lost` the notices raised before binding failed: PG has already sent
/// them when it reports the error.
pub fn bind_statement_keeping(stmt: &RawStatement, ctx: &BindContext, lost: &mut Vec<PgError>) -> Result<BindOutput> {
    let mut b = Binder::new(ctx, &stmt.source);
    b.identity_groups = stmt.identity_groups.iter().cloned().collect();
    b.fk_set_groups = stmt.fk_set_groups.clone();
    b.view_trailer = stmt.view_trailer.clone();
    b.index_opclass_opts = stmt.index_opclass_opts.clone();
    b.overriding = stmt.overriding;
    b.cte_overriding = stmt.cte_overriding.clone();
    b.table_layout = stmt.table_layout.clone();
    b.explained_cursor = stmt.explained_cursor;
    b.schema_elements = stmt.schema_elements.clone();
    b.storing_definition = super::plhook::is_storing(&stmt.source);
    classify::check_supported(&stmt.parsed, first_token(&stmt.text), Some(stmt.pos))?;
    if let Parsed::Ast(ast) = &stmt.parsed {
        if matches!(&**ast, Statement::Prepare { .. }) {
            b.scratch.insert(STMT_TEXT_KEY, stmt.text.clone());
            b.scratch.insert(utility::PREPARE_POS_KEY, stmt.pos.to_string());
            b.scratch.insert(utility::PREPARE_SOURCE_KEY, stmt.source.text().to_string());
        }
        if matches!(&**ast, Statement::Explain { .. })
            && let Some(pos) = utility::explain_body_pos(&stmt.text, stmt.pos) {
                b.scratch.insert(EXPLAIN_BODY_POS_KEY, pos.to_string());
            }
        if matches!(&**ast, Statement::DropFunction(_)) && is_drop_routine_text(&stmt.text) {
            b.scratch.insert(DROP_ROUTINE_KEY, "routine".to_string());
        }
        if matches!(&**ast, Statement::Drop { .. }) && is_drop_domain_text(&stmt.text) {
            b.scratch.insert(DROP_DOMAIN_KEY, "domain".to_string());
        }
        if matches!(&**ast, Statement::Drop { .. }) && crate::parser::is_foreign_table_text(&stmt.text, "DROP") {
            b.scratch.insert(DROP_FOREIGN_TABLE_KEY, "foreign table".to_string());
        }
        if matches!(&**ast, Statement::Grant(_) | Statement::Revoke(_)) {
            if let Some(kind) = grant_routine_text(&stmt.text) {
                b.scratch.insert(GRANT_ROUTINE_KEY, kind.to_string());
            }
            let further = crate::parser::grant_further_routines(&stmt.text);
            if !further.is_empty() {
                b.scratch.insert(GRANT_FURTHER_ROUTINES_KEY, further.join(";"));
            }
        }
    }
    let bind = |b: &mut Binder<'_>| match &stmt.parsed {
        Parsed::Ast(ast) => bind_inner_statement(b, ast, true),
        Parsed::Extra(extra) => bind_extra_statement(b, extra),
    };
    let rewritten = super::rule_rewrite::bind_levels(&mut b, bind).and_then(|levels| super::rule_rewrite::rewrite(&mut b, levels));
    let mut statement = match rewritten {
        Ok(statement) => statement,
        Err(error) => {
            lost.append(&mut b.notices);
            return Err(error);
        }
    };
    let may_be_alter_foreign_table = match &statement {
        BoundStatement::AlterTable(_) => true,
        BoundStatement::Alter(action) => matches!(
            action.as_ref(),
            crate::ir::AlterAction::RenameRelation { .. }
                | crate::ir::AlterAction::SetRelationSchema { .. }
                | crate::ir::AlterAction::RelationOwner { .. }
        ),
        _ => false,
    };
    if may_be_alter_foreign_table && crate::parser::is_foreign_table_text(&stmt.text, "ALTER") {
        super::ddl_alter::require_foreign_table(b.env, &mut statement)?;
    }
    super::collation::assign_statement(&b, &mut statement)?;
    let param_types = params::finalize(&mut b)?;
    Ok(BindOutput { statement, param_types, notices: b.notices, views: b.views, depends_on_role: b.depends_on_role.get() })
}

/// Route an AST statement to its binder (routing table). `top_level` = it is the statement the
/// client submitted (matters for data-modifying CTE placement and transaction-control restrictions).
pub fn bind_inner_statement(b: &mut Binder, stmt: &Statement, top_level: bool) -> Result<BoundStatement> {
    if !top_level && is_transaction_control(stmt) {
        return Err(diag::syntax_error_near(&first_token_of(stmt), None));
    }
    match stmt {
        // --- queries and DML ---
        // `SELECT ... INTO` is handled inside `bind_query_statement` (select.rs, module docs).
        Statement::Query(q) => select::bind_query_statement(b, q),
        Statement::Insert(ins) => insert::bind_insert(b, ins),
        Statement::Update(u) => update_delete::bind_update(b, u),
        Statement::Delete(d) => update_delete::bind_delete(b, d),
        Statement::Merge(m) => merge::bind_merge(b, m),
        Statement::CreatePolicy(p) => super::ddl_policy::bind_create_policy(b, p),
        Statement::AlterPolicy(p) => super::ddl_policy::bind_alter_policy(b, p),
        Statement::DropPolicy(p) => super::ddl_policy::bind_drop_policy(b, p),
        Statement::Truncate(_) => ddl_drop::bind_truncate(b, stmt),

        // --- CREATE ---
        Statement::CreateTable(ct) => ddl_table::bind_create_table(b, ct),
        Statement::CreateIndex(ci) => ddl_index::bind_create_index(b, ci),
        Statement::CreateView(_) => ddl_view::bind_create_view(b, stmt),
        Statement::CreateSchema { .. } => ddl_objects::bind_create_schema(b, stmt),
        Statement::CreateType { name, representation } => {
            ddl_objects::bind_create_type(b, name, representation.as_ref())
        }
        Statement::CreateDomain(_) => ddl_objects::bind_create_domain(b, stmt),
        Statement::CreateDatabase { .. } => ddl_objects::bind_create_database(b, stmt),

        // --- ALTER ---
        Statement::AlterTable(at) => ddl_alter::bind_alter_table(b, at),
        Statement::AlterIndex { .. } => ddl_alter::bind_alter_index(b, stmt),
        Statement::AlterView { .. } => ddl_alter::bind_alter_view(b, stmt),
        Statement::AlterSchema(_) => ddl_alter_other::bind_alter_schema(b, stmt),
        Statement::AlterType(_) => ddl_alter_other::bind_alter_type(b, stmt),
        Statement::AlterRole { .. } | Statement::AlterUser(_) => ddl_alter_other::bind_alter_role(b, stmt),

        // --- DROP / TRUNCATE / COMMENT ---
        Statement::Drop { .. } | Statement::DropFunction(_) | Statement::DropDomain(_) | Statement::DropProcedure { .. } => {
            ddl_drop::bind_drop(b, stmt)
        }
        Statement::Comment { .. } => ddl_drop::bind_comment(b, stmt),

        // --- privileges ---
        // Role membership (`GRANT r TO m`, `REVOKE r FROM m`) arrives via `ExtraStatement::{GrantRole, RevokeRole}`.
        Statement::Grant(g) if g.objects.is_none() => {
            Err(PgError::internal("role membership GRANT must be routed through ExtraStatement::GrantRole"))
        }
        Statement::Revoke(r) if r.objects.is_none() => {
            Err(PgError::internal("role membership REVOKE must be routed through ExtraStatement::RevokeRole"))
        }
        Statement::Grant(_) | Statement::Revoke(_) => ddl_grant::bind_grant(b, stmt),

        // --- transactions, session, SHOW / SET / DISCARD ---
        Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. } => utility_session::bind_transaction(b, stmt),
        Statement::Set(_) | Statement::Reset(_) => utility_session::bind_set(b, stmt),
        Statement::ShowVariable { .. } => utility_session::bind_show(b, stmt),
        Statement::Discard { .. } => utility_session::bind_discard(b, stmt),
        Statement::Load { extension_name } => utility_session::bind_load(extension_name),

        // --- prepared statements, EXPLAIN, LISTEN/NOTIFY, LOCK, maintenance, EXECUTE ---
        Statement::Prepare { .. } => {
            let text = b
                .scratch
                .get(STMT_TEXT_KEY)
                .cloned()
                .ok_or_else(|| PgError::internal("statement text not available for PREPARE"))?;
            utility::bind_prepare(b, stmt, &text)
        }
        Statement::Execute { .. } => utility::bind_execute(b, stmt),
        Statement::Deallocate { .. } => utility::bind_deallocate(b, stmt),
        Statement::Explain { .. } => utility::bind_explain(b, stmt),
        Statement::LISTEN { .. } | Statement::UNLISTEN { .. } | Statement::NOTIFY { .. } => utility::bind_notify(b, stmt),
        Statement::Lock(_) => utility::bind_lock(b, stmt),
        Statement::Analyze(_) | Statement::Vacuum(_) => utility::bind_maintenance(b, Some(stmt), None),

        // --- statements routed by classify but without a dedicated arm above ---
        Statement::Call(_) => ddl_function::bind_call(b, stmt),

        other => Err(unrouted(other)),
    }
}

/// Route an `ExtraStatement` (the PostgreSQL statements `sqlparser` cannot parse).
pub fn bind_extra_statement(b: &mut Binder, stmt: &ExtraStatement) -> Result<BoundStatement> {
    match stmt {
        ExtraStatement::Copy(c) => copy::bind_copy(b, c),
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::Foreign(crate::ext_stmt::ForeignStmt::TableMixed {
            foreign,
            alter,
            slots,
        })) => super::ddl_foreign_alter::bind_mixed(b, *foreign, alter, slots),
        ExtraStatement::Ext(s) => super::ddl_ext::bind_ext(b, s),
        ExtraStatement::Trigger(s) => super::ddl_trigger::bind_trigger_statement(b, s),
        ExtraStatement::Rule(r) => super::rule_ddl::bind_rule(b, r),
        ExtraStatement::CreateTableAsExecute { create, execute, explain } => {
            let bound = super::ddl_table::bind_create_table_as_execute(b, create, execute)?;
            let Some(explain) = explain else {
                return Ok(bound);
            };
            let BoundStatement::Explain(mut wrapper) = utility::bind_explain(b, explain)? else {
                return Err(PgError::internal("EXPLAIN did not bind as EXPLAIN"));
            };
            wrapper.statement = Box::new(bound);
            Ok(BoundStatement::Explain(wrapper))
        }
        ExtraStatement::RefreshMaterializedView { name, concurrently, with_data } => {
            ddl_view::bind_refresh_matview(b, name, *concurrently, *with_data)
        }
        ExtraStatement::Reindex { .. } | ExtraStatement::Cluster { .. } | ExtraStatement::Checkpoint => {
            utility::bind_maintenance(b, None, Some(stmt))
        }
        ExtraStatement::TwoPhase(t) => Ok(BoundStatement::Transaction(t.clone())),
        ExtraStatement::SetConstraints { names, deferred } => {
            utility_session::bind_set_constraints(b, names.as_deref(), *deferred)
        }
        ExtraStatement::TransactionModes { kind, isolation, read_only, deferrable } => {
            utility_session::bind_transaction_modes(*kind, *isolation, *read_only, *deferrable)
        }
        ExtraStatement::CreateRoutine(cr) => super::routine::bind_create_routine(b, cr),
        ExtraStatement::AlterRoutine(ar) => super::routine_alter::bind_alter_routine(b, ar),
        ExtraStatement::Do { language, code } => ddl_function::bind_do(b, language.as_ref(), code),
        ExtraStatement::AlterSequence { if_exists, name, action } => {
            ddl_alter_other::bind_alter_sequence(b, *if_exists, name, action)
        }
        ExtraStatement::CreateSequence { temporary, unlogged, if_not_exists, name, options } => {
            ddl_objects::bind_create_sequence(b, *temporary, *unlogged, *if_not_exists, name, options)
        }
        ExtraStatement::CreateRole { kind, name, options } => ddl_objects::bind_create_role(b, *kind, name, options),
        ExtraStatement::AlterRole { name, options, drop_members } => {
            ddl_alter_other::bind_alter_role_options(b, name, options, *drop_members)
        }
        ExtraStatement::RenameGroup { name, new_name } => ddl_alter_other::bind_rename_group(b, name, new_name),
        ExtraStatement::AlterRoleSetting { name, database, change } => {
            ddl_alter_other::bind_alter_role_setting(b, name, database.as_ref(), change)
        }
        ExtraStatement::AlterDomain { name, action } => ddl_alter_other::bind_alter_domain(b, name, action),
        ExtraStatement::CreateDatabase { name, options } => ddl_objects::bind_create_database_options(b, name, options),
        ExtraStatement::AlterDatabase { name, action } => ddl_alter_other::bind_alter_database(b, name, action),
        ExtraStatement::AlterMaterializedView { if_exists, name, action } => {
            ddl_alter_other::bind_alter_matview(b, *if_exists, name, action)
        }
        ExtraStatement::AlterMaterializedViewCmds { if_exists, name, cmds } => {
            ddl_alter_other::bind_alter_matview_cmds(b, *if_exists, name, cmds)
        }
        ExtraStatement::AlterIndex { if_exists, name, actions } => {
            ddl_alter::bind_alter_index_options(b, *if_exists, name, actions)
        }
        ExtraStatement::AlterIndexColumnOptions { if_exists, name, set } => {
            ddl_alter::bind_alter_index_column_options(b, *if_exists, name, *set)
        }
        ExtraStatement::AlterIndexColumnStatistics { if_exists, name, column, target } => {
            ddl_alter::bind_alter_index_column_statistics(b, *if_exists, name, column, *target)
        }
        ExtraStatement::AlterAllInTablespace { kind, from, owners, to, nowait } => {
            ddl_alter_other::bind_alter_all_in_tablespace(b, *kind, from, owners, to, *nowait)
        }
        ExtraStatement::CreateTablespace { .. }
        | ExtraStatement::DropTablespace { .. }
        | ExtraStatement::AlterTablespace { .. } => ddl_alter_other::bind_tablespace(b, stmt),
        ExtraStatement::AlterIndexRename { if_exists, name, new_name } => {
            ddl_alter::bind_alter_index_rename(b, *if_exists, name, new_name)
        }
        ExtraStatement::AttachPartition { if_exists, name, partition, for_values } => {
            ddl_alter::bind_attach_partition(b, *if_exists, name, partition, for_values)
        }
        ExtraStatement::AttachIndexPartition { name, partition } => {
            ddl_alter::bind_attach_index_partition(b, name, partition)
        }
        ExtraStatement::AlterView { if_exists, name, actions } => {
            ddl_alter::bind_alter_view_options(b, *if_exists, name, actions)
        }
        ExtraStatement::AlterViewColumnDefault { if_exists, name, column, default } => {
            ddl_alter::bind_alter_view_column_default(b, *if_exists, name, column, default.as_ref())
        }
        ExtraStatement::AlterTypeSetSchema { name, schema } => {
            ddl_alter_other::bind_alter_type_set_schema(b, name, schema)
        }
        ExtraStatement::AlterTableSetSchema { if_exists, name, schema } => {
            ddl_alter_other::bind_alter_table_set_schema(b, *if_exists, name, schema)
        }
        ExtraStatement::GrantRole { roles, grantees, options, grantor } => {
            ddl_grant::bind_grant_role_extra(b, roles, grantees, options, grantor.as_ref())
        }
        ExtraStatement::RevokeRole { option_for, roles, grantees, grantor, cascade } => {
            ddl_grant::bind_revoke_role_extra(b, option_for.as_ref(), roles, grantees, grantor.as_ref(), *cascade)
        }
        ExtraStatement::AlterDefaultPrivileges(stmt) => ddl_grant::bind_alter_default_privileges(b, stmt),
        ExtraStatement::ParameterGrant(stmt) => ddl_grant::bind_parameter_grant(b, stmt),
        ExtraStatement::AlterTableOptions { if_exists, name, actions } => {
            ddl_alter::bind_alter_table_options(b, *if_exists, name, actions)
        }
        ExtraStatement::AlterTableCluster { if_exists, name, index } => {
            ddl_alter::bind_alter_table_cluster(b, *if_exists, name, index.as_ref())
        }
        ExtraStatement::AlterTableInherit { if_exists, name, parent, inherit } => {
            ddl_alter::bind_alter_table_inherit(b, *if_exists, name, parent, *inherit)
        }
        ExtraStatement::AlterTableOf { if_exists, name, of_type } => {
            ddl_alter::bind_alter_table_of(b, *if_exists, name, of_type.as_ref())
        }
        ExtraStatement::DetachPartition { if_exists, name, partition, mode } => {
            ddl_alter::bind_detach_partition(b, *if_exists, name, partition, *mode)
        }
        ExtraStatement::AlterTypeOwner { name, role } => ddl_alter_other::bind_alter_type_owner(b, name, role),
        ExtraStatement::AlterViewOwner { if_exists, name, role } => {
            ddl_alter_other::bind_alter_view_owner(b, *if_exists, name, role)
        }
        ExtraStatement::AlterViewRename { if_exists, name, action } => {
            ddl_alter_other::bind_alter_view_rename(b, *if_exists, name, action)
        }
        ExtraStatement::AlterTypeRenameAttribute { name, old, new, cascade } => {
            ddl_alter_other::bind_alter_type_rename_attribute(b, name, old, new, *cascade)
        }
        ExtraStatement::DropDatabase { .. } | ExtraStatement::DropOwned { .. } | ExtraStatement::ReassignOwned { .. } => {
            ddl_drop::bind_owned(b, stmt)
        }
        ExtraStatement::Maintenance { vacuum, options, targets } => utility::bind_vacuum(b, *vacuum, options, targets),
        ExtraStatement::CommentRoutine { kind, name, args, comment } => {
            ddl_drop::bind_comment_routine(b, *kind, name, args.as_deref(), comment.as_deref())
        }
        ExtraStatement::CommentConstraint { name, table, domain, comment } => {
            ddl_drop::bind_comment_constraint(b, name, table, *domain, comment.as_deref())
        }
        ExtraStatement::LargeObject { oid, action } => ddl_alter_other::bind_large_object(b, oid, action),
        ExtraStatement::AlterSystem(statement) => utility_session::bind_alter_system(b, statement),
        ExtraStatement::Unsupported { feature } => Err(diag::unsupported_construct(feature, None)),
    }
}

/// True for the transaction-control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE).
fn is_transaction_control(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::StartTransaction { .. }
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint { .. }
            | Statement::ReleaseSavepoint { .. }
    )
}

/// Error for a statement that reached the router without an arm. `classify` decides the error:
/// `Handled` families are a binder bug (XX000), the rest are the same errors `check_supported` gives.
fn unrouted(stmt: &Statement) -> PgError {
    match classify::classify(stmt) {
        StmtClass::Handled(family) => PgError::internal(format!("statement not routed: {}", family_name(family))),
        StmtClass::Unsupported(feature) => diag::unsupported_construct(feature, None),
        StmtClass::NotPostgres => diag::syntax_error_near(&first_token_of(stmt), None),
    }
}

/// Debug name of a family for the internal-error text.
fn family_name(family: StmtFamily) -> String {
    format!("{family:?}")
}

/// First whitespace-delimited token of a statement text (the token PG names in 42601).
fn first_token(text: &str) -> &str {
    text.split_whitespace().next().unwrap_or("")
}

/// First token of a parsed statement, as written in its canonical rendering.
fn first_token_of(stmt: &Statement) -> String {
    let rendered = stmt.to_string();
    first_token(&rendered).to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pgarbor_catalog::{testing, CatalogEnv};
    use pgarbor_common::SqlState;
    use pgarbor_types::context::IoConfig;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::{bind_extra_statement, bind_inner_statement};
    use crate::binder::context::{BindContext, BindSession, Binder};
    use crate::binder::bind;
    use crate::extra_stmt::ExtraStatement;
    use crate::parser::{Parsed, RawStatement};
    use crate::source::SourceMap;

    fn parse_one_ast(sql: &str) -> sqlparser::ast::Statement {
        Parser::parse_sql(&PostgreSqlDialect {}, sql)
            .expect("test SQL parses with sqlparser")
            .into_iter()
            .next()
            .expect("test SQL has one statement")
    }

    fn raw(sql: &str) -> RawStatement {
        RawStatement {
            parsed: Parsed::Ast(Box::new(parse_one_ast(sql))),
            identity_groups: Vec::new(),
            fk_set_groups: Vec::new(),
            view_trailer: None,
            index_opclass_opts: Vec::new(),
            overriding: None,
            cte_overriding: Vec::new(),
            table_layout: None,
            schema_elements: Vec::new(),
            explained_cursor: None,
            text: sql.to_string(),
            byte_start: 0,
            byte_end: sql.len(),
            pos: 1,
            index: 0,
            source: Arc::new(SourceMap::new(sql)),
        }
    }

    fn ctx(env: &CatalogEnv) -> BindContext<'_> {
        BindContext {
            env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        }
    }

    #[test]
    fn unsupported_family_is_0a000() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let err = bind(&raw("DECLARE c CURSOR FOR SELECT 1"), &c).expect_err("cursors are not supported");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn unrouted_unsupported_is_0a000_not_xx000() {
        // Reaching the router directly (not via check_supported): the classify error is raised,
        // never an internal error. Handled families without an arm would be XX000 instead.
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let src = SourceMap::new("DECLARE c CURSOR FOR SELECT 1");
        let mut b = Binder::new(&c, &src);
        let stmt = parse_one_ast("DECLARE c CURSOR FOR SELECT 1");
        let err = bind_inner_statement(&mut b, &stmt, true).expect_err("cursors are not supported");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn unsupported_extra_is_0a000() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let src = SourceMap::new("");
        let mut b = Binder::new(&c, &src);
        let extra = ExtraStatement::Unsupported { feature: "CREATE RULE".to_string() };
        let err = bind_extra_statement(&mut b, &extra).expect_err("rules are not supported");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn nested_transaction_control_is_42601() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let src = SourceMap::new("BEGIN");
        let mut b = Binder::new(&c, &src);
        let stmt = parse_one_ast("BEGIN");
        let err = bind_inner_statement(&mut b, &stmt, false).expect_err("BEGIN cannot be nested");
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
    }

    #[test]
    fn begin_binds_without_catalog() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("BEGIN"), &c).expect("BEGIN binds");
        assert_eq!(out.statement.tag(), "BEGIN");
        assert!(out.param_types.is_empty());
    }

    #[test]
    fn select_one_has_no_params() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("SELECT 1"), &c).expect("SELECT 1 binds");
        assert!(out.param_types.is_empty());
    }

    #[test]
    fn select_cast_param_is_int4() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("SELECT $1::int"), &c).expect("SELECT $1::int binds");
        assert_eq!(out.param_types.len(), 1);
        assert_eq!(out.param_types[0].oid, pgarbor_types::oids::INT4);
    }

    #[test]
    fn show_search_path_binds() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("SHOW search_path"), &c).expect("SHOW binds");
        assert_eq!(out.statement.tag(), "SHOW");
    }

}
