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

use pgarbor_common::{PgError, Result, SqlState};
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
    grant_routine_text, is_alter_procedure_text, is_alter_routine_text, is_create_procedure_text, is_drop_domain_text,
    is_drop_routine_text, Parsed, RawStatement,
};

/// Key under which [`bind_statement`] stores the statement text in `Binder::scratch` (read by PREPARE).
const STMT_TEXT_KEY: &str = "statement text";

/// `Binder::scratch` key set for `EXPLAIN` by [`bind_statement`]: the 1-based character position of the
/// first token after the EXPLAIN option header (decimal text). sqlparser gives some inner statements
/// (e.g. `DROP`) no span, so `utility::bind_explain` reads the position from here for its 42601.
pub(super) const EXPLAIN_BODY_POS_KEY: &str = "explain body pos";

/// `Binder::scratch` key set for `ALTER PROCEDURE` (the parser turns it into `Statement::AlterFunction`,
/// see `parser::alter_procedure_as_function`); read by `ddl_alter_other::bind_alter_function`.
pub(super) const ALTER_PROCEDURE_KEY: &str = "alter procedure";

/// `Binder::scratch` key set with ALTER PROCEDURE: comma-separated 1-based positions of each action
/// clause (for errors that point at one action).
pub(super) const ALTER_ACTION_POS_KEY: &str = "alter action positions";

/// Byte offsets (inside `text`) of the action clauses of `ALTER PROCEDURE name(args) action ...`:
/// top-level words that start an alter-function action, after the argument list.
fn alter_action_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut depth, mut words, mut after_args) = (0usize, 0i32, 0usize, false);
    let mut prev = String::new();
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\'' || c == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != c {
                i += 1;
            }
            i += 1;
            if depth == 0 {
                words += 1;
                prev.clear();
            }
            continue;
        }
        if c == b'(' {
            depth += 1;
            i += 1;
            continue;
        }
        if c == b')' {
            depth -= 1;
            if depth == 0 {
                after_args = true;
            }
            i += 1;
            continue;
        }
        if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
            let st = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                i += 1;
            }
            if depth == 0 {
                words += 1;
                let w = text[st..i].to_ascii_lowercase();
                if after_args || words > 3 {
                    let starter = matches!(
                        w.as_str(),
                        "immutable" | "stable" | "volatile" | "strict" | "called" | "returns" | "not" | "external"
                            | "parallel" | "cost" | "rows" | "support" | "set" | "reset"
                    ) || (w == "leakproof" && prev != "not")
                        || (w == "security" && prev != "external");
                    if starter {
                        out.push(st);
                    }
                }
                prev = w;
            }
            continue;
        }
        i += 1;
    }
    out
}

/// `Binder::scratch` key set for `ALTER ROUTINE` (same parser rewrite as `ALTER PROCEDURE`); the name
/// then resolves to a function, procedure or aggregate. Read by `ddl_alter_other::bind_alter_function`.
pub(super) const ALTER_ROUTINE_KEY: &str = "alter routine";

/// `Binder::scratch` key set for `CREATE [OR REPLACE] PROCEDURE` (the parser turns it into
/// `Statement::CreateFunction`, see `parser::create_procedure_as_function`); read by
/// `ddl_function::create_function`.
pub(super) const CREATE_PROCEDURE_KEY: &str = "create procedure";

/// `Binder::scratch` key set for a GRANT/REVOKE whose object keyword is `ROUTINE` (`"routine"`) or
/// `ALL ROUTINES IN SCHEMA` (`"all routines"`); the parser rewrites both to the sqlparser FUNCTION forms
/// (`parser::routine_grant_as_function`). Read by `ddl_grant::resolve_objects`.
pub(super) const GRANT_ROUTINE_KEY: &str = "grant routine";

/// `Binder::scratch` key set for `DROP ROUTINE` (the parser turns it into `Statement::DropFunction`, see
/// `parser::drop_routine_as_function`); the name then resolves to a function or a procedure (PG
/// `OBJECT_ROUTINE`). Read by `ddl_drop::bind_drop`.
pub(super) const DROP_ROUTINE_KEY: &str = "drop routine";

/// `Binder::scratch` key set for a multi-name `DROP DOMAIN` (the parser turns it into `Statement::Drop` with
/// `DROP TYPE`, see `parser::drop_domain_list_as_type`). Read by `ddl_drop::bind_drop`.
pub(super) const DROP_DOMAIN_KEY: &str = "drop domain";

/// Bind one statement (module docs).
pub fn bind_statement(stmt: &RawStatement, ctx: &BindContext) -> Result<BindOutput> {
    let mut b = Binder::new(ctx, &stmt.source);
    b.identity_groups = stmt.identity_groups.iter().cloned().collect();
    b.fk_set_groups = stmt.fk_set_groups.clone();
    b.view_trailer = stmt.view_trailer.clone();
    b.overriding = stmt.overriding;
    classify::check_supported(&stmt.parsed, first_token(&stmt.text), Some(stmt.pos))?;
    if let Parsed::Ast(ast) = &stmt.parsed {
        if matches!(&**ast, Statement::Prepare { .. }) {
            b.scratch.insert(STMT_TEXT_KEY, stmt.text.clone());
        }
        if matches!(&**ast, Statement::Explain { .. }) {
            if let Some(pos) = utility::explain_body_pos(&stmt.text, stmt.pos) {
                b.scratch.insert(EXPLAIN_BODY_POS_KEY, pos.to_string());
            }
        }
        if matches!(&**ast, Statement::AlterFunction(_)) && is_alter_procedure_text(&stmt.text) {
            b.scratch.insert(ALTER_PROCEDURE_KEY, "procedure".to_string());
            let starts: Vec<String> = alter_action_starts(&stmt.text)
                .into_iter()
                .map(|off| stmt.source.pos_of_byte(stmt.byte_start + off).to_string())
                .collect();
            b.scratch.insert(ALTER_ACTION_POS_KEY, starts.join(","));
        }
        if matches!(&**ast, Statement::AlterFunction(_)) && is_alter_routine_text(&stmt.text) {
            b.scratch.insert(ALTER_ROUTINE_KEY, "routine".to_string());
        }
        if matches!(&**ast, Statement::DropFunction(_)) && is_drop_routine_text(&stmt.text) {
            b.scratch.insert(DROP_ROUTINE_KEY, "routine".to_string());
        }
        if matches!(&**ast, Statement::Drop { .. }) && is_drop_domain_text(&stmt.text) {
            b.scratch.insert(DROP_DOMAIN_KEY, "domain".to_string());
        }
        if matches!(&**ast, Statement::CreateFunction(_)) && is_create_procedure_text(&stmt.text) {
            b.scratch.insert(CREATE_PROCEDURE_KEY, "procedure".to_string());
        }
        if matches!(&**ast, Statement::Grant(_) | Statement::Revoke(_)) {
            if let Some(kind) = grant_routine_text(&stmt.text) {
                b.scratch.insert(GRANT_ROUTINE_KEY, kind.to_string());
            }
        }
    }
    let statement = match &stmt.parsed {
        Parsed::Ast(ast) => bind_inner_statement(&mut b, &**ast, true)?,
        Parsed::Extra(extra) => bind_extra_statement(&mut b, extra)?,
    };
    let statement = super::rule_rewrite::rewrite(&mut b, statement)?;
    let param_types = params::finalize(&mut b)?;
    Ok(BindOutput { statement, param_types, notices: b.notices })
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
        Statement::Query(q) => select::bind_query_statement(b, &**q),
        Statement::Insert(ins) => insert::bind_insert(b, ins),
        Statement::Update(u) => update_delete::bind_update(b, u),
        Statement::Delete(d) => update_delete::bind_delete(b, d),
        Statement::Merge(m) => merge::bind_merge(b, m),
        Statement::CreatePolicy(p) => super::ddl_policy::bind_create_policy(b, p),
        Statement::AlterPolicy(p) => super::ddl_policy::bind_alter_policy(b, p),
        Statement::DropPolicy(p) => super::ddl_policy::bind_drop_policy(b, p),
        Statement::Copy { .. } => copy::bind_copy(b, stmt),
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
        Statement::CreateTrigger(t) => bind_create_trigger(b, t),
        Statement::DropTrigger(t) => bind_drop_trigger(b, t),
        Statement::CreateFunction(_) | Statement::CreateProcedure { .. } => ddl_function::bind_create_function(b, stmt),

        // --- ALTER ---
        Statement::AlterTable(at) => ddl_alter::bind_alter_table(b, at),
        Statement::AlterIndex { .. } => ddl_alter::bind_alter_index(b, stmt),
        Statement::AlterView { .. } => ddl_alter::bind_alter_view(b, stmt),
        Statement::AlterSchema(_) => ddl_alter_other::bind_alter_schema(b, stmt),
        Statement::AlterFunction(_) => ddl_alter_other::bind_alter_function(b, stmt),
        Statement::AlterType(_) => ddl_alter_other::bind_alter_type(b, stmt),
        Statement::AlterRole { .. } | Statement::AlterUser(_) => ddl_alter_other::bind_alter_role(b, stmt),

        // --- DROP / TRUNCATE / COMMENT ---
        Statement::Drop { .. } | Statement::DropFunction(_) | Statement::DropDomain(_) | Statement::DropProcedure { .. } => {
            ddl_drop::bind_drop(b, stmt)
        }
        Statement::Comment { .. } => ddl_drop::bind_comment(b, stmt),

        // --- privileges ---
        // Without `ON <objects>` the statement is role membership (`GRANT r TO m`, `REVOKE r FROM m`):
        // PostgreSQL's grammar requires `ON` for privilege grants, so `objects: None` is unambiguous.
        Statement::Grant(g) if g.objects.is_none() => ddl_grant::bind_grant_role(b, stmt),
        Statement::Revoke(r) if r.objects.is_none() => ddl_grant::bind_grant_role(b, stmt),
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
        ExtraStatement::Ext(s) => super::ddl_ext::bind_ext(b, s),
        ExtraStatement::Rule(r) => super::rule_ddl::bind_rule(b, r),
        ExtraStatement::RefreshMaterializedView { name, concurrently, with_data } => {
            ddl_view::bind_refresh_matview(b, name, *concurrently, *with_data)
        }
        ExtraStatement::Reindex { .. } | ExtraStatement::Cluster { .. } | ExtraStatement::Checkpoint => {
            utility::bind_maintenance(b, None, Some(stmt))
        }
        ExtraStatement::SetConstraints { names, deferred } => {
            utility_session::bind_set_constraints(b, names.as_deref(), *deferred)
        }
        ExtraStatement::TransactionModes { kind, isolation, read_only, deferrable } => {
            utility_session::bind_transaction_modes(*kind, *isolation, *read_only, *deferrable)
        }
        ExtraStatement::Do { language, code } => ddl_function::bind_do(b, language.as_ref(), code),
        ExtraStatement::AlterSequence { if_exists, name, action } => {
            ddl_alter_other::bind_alter_sequence(b, *if_exists, name, action)
        }
        ExtraStatement::CreateSequence { temporary, unlogged, if_not_exists, name, options } => {
            ddl_objects::bind_create_sequence(b, *temporary, *unlogged, *if_not_exists, name, options)
        }
        ExtraStatement::CreateRole { kind, name, options } => ddl_objects::bind_create_role(b, *kind, name, options),
        ExtraStatement::AlterRole { name, options } => ddl_alter_other::bind_alter_role_options(b, name, options),
        ExtraStatement::AlterDomain { name, action } => ddl_alter_other::bind_alter_domain(b, name, action),
        ExtraStatement::AlterDatabase { name, action } => ddl_alter_other::bind_alter_database(b, name, action),
        ExtraStatement::AlterMaterializedView { if_exists, name, action } => {
            ddl_alter_other::bind_alter_matview(b, *if_exists, name, action)
        }
        ExtraStatement::AlterIndex { if_exists, name, actions } => {
            ddl_alter::bind_alter_index_options(b, *if_exists, name, actions)
        }
        ExtraStatement::AlterIndexAllInTablespace { from, to } => ddl_alter::bind_alter_index_all_tablespace(b, from, to),
        ExtraStatement::AlterIndexRename { if_exists, name, new_name } => {
            ddl_alter::bind_alter_index_rename(b, *if_exists, name, new_name)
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
        ExtraStatement::AlterTableOptions { if_exists, name, actions } => {
            ddl_alter::bind_alter_table_options(b, *if_exists, name, actions)
        }
        ExtraStatement::AlterTableCluster { if_exists, name, index } => {
            ddl_alter::bind_alter_table_cluster(b, *if_exists, name, index.as_ref())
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
        ExtraStatement::DropOwned { .. } | ExtraStatement::ReassignOwned { .. } => ddl_drop::bind_owned(b, stmt),
        ExtraStatement::Maintenance { vacuum, options, table, columns } => {
            utility::bind_maintenance_options(b, *vacuum, options, table.as_ref(), columns)
        }
        ExtraStatement::CommentRoutine { kind, name, args, comment } => {
            ddl_drop::bind_comment_routine(b, *kind, name, args.as_deref(), comment.as_deref())
        }
        ExtraStatement::CommentConstraint { name, table, domain, comment } => {
            ddl_drop::bind_comment_constraint(b, name, table, *domain, comment.as_deref())
        }
        ExtraStatement::LargeObject { oid, action } => ddl_alter_other::bind_large_object(b, oid, action),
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

    use super::{alter_action_starts, bind_extra_statement, bind_inner_statement};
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
            overriding: None,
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
        }
    }

    #[test]
    fn unsupported_family_is_0a000() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let err = bind(&raw("DROP TRIGGER t ON x CASCADE"), &c).expect_err("triggers are not supported");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn unrouted_unsupported_is_0a000_not_xx000() {
        // Reaching the router directly (not via check_supported): the classify error is raised,
        // never an internal error. Handled families without an arm would be XX000 instead.
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let src = SourceMap::new("DROP TRIGGER t ON x CASCADE");
        let mut b = Binder::new(&c, &src);
        let stmt = parse_one_ast("DROP TRIGGER t ON x CASCADE");
        let err = bind_inner_statement(&mut b, &stmt, true).expect_err("triggers are not supported");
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
    #[ignore = "needs SQL-40 and SQL-06"]
    fn begin_binds_without_catalog() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("BEGIN"), &c).expect("BEGIN binds");
        assert_eq!(out.statement.tag(), "BEGIN");
        assert!(out.param_types.is_empty());
    }

    #[test]
    #[ignore = "needs SQL-16 and SQL-06"]
    fn select_one_has_no_params() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("SELECT 1"), &c).expect("SELECT 1 binds");
        assert!(out.param_types.is_empty());
    }

    #[test]
    #[ignore = "needs SQL-16 and SQL-06"]
    fn select_cast_param_is_int4() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("SELECT $1::int"), &c).expect("SELECT $1::int binds");
        assert_eq!(out.param_types.len(), 1);
        assert_eq!(out.param_types[0].oid, pgarbor_types::oids::INT4);
    }

    #[test]
    #[ignore = "needs SQL-40 and SQL-06"]
    fn show_search_path_binds() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap catalog");
        let c = ctx(&env);
        let out = bind(&raw("SHOW search_path"), &c).expect("SHOW binds");
        assert_eq!(out.statement.tag(), "SHOW");
    }

    #[test]
    fn alter_action_starts_finds_each_clause() {
        let t = "ALTER PROCEDURE p(integer) SECURITY DEFINER NOT LEAKPROOF EXTERNAL SECURITY INVOKER COST 10";
        let got: Vec<&str> = alter_action_starts(t).into_iter().map(|o| &t[o..o + 4]).collect();
        assert_eq!(got, vec!["SECU", "NOT ", "EXTE", "COST"]);
    }
}

fn trigger_name(b: &mut Binder<'_>, name: &sqlparser::ast::ObjectName) -> Result<String> {
    match name.0.as_slice() {
        [part] => part.as_ident().map(|id| b.ident(id))
            .ok_or_else(|| PgError::unimplemented("SQL-04", "trigger name")),
        _ => Err(PgError::unimplemented("SQL-04", "qualified trigger name")),
    }
}

fn bind_create_trigger(b: &mut Binder<'_>, t: &sqlparser::ast::CreateTrigger) -> Result<BoundStatement> {
    use pgarbor_catalog::model::object::{Trigger, TriggerEvent};
    use sqlparser::ast::{TriggerEvent as Event, TriggerObject, TriggerObjectKind, TriggerPeriod};

    let unsupported = || PgError::unimplemented("SQL-04", "CREATE TRIGGER variant");
    if t.or_alter || t.temporary || t.or_replace || t.is_constraint
        || t.period != Some(TriggerPeriod::Before) || !t.period_before_table
        || !matches!(t.trigger_object, Some(TriggerObjectKind::ForEach(TriggerObject::Row) | TriggerObjectKind::For(TriggerObject::Row)))
        || t.condition.is_some() || t.characteristics.is_some()
        || !t.referencing.is_empty() || t.referenced_table_name.is_some()
        || t.statements.is_some() || t.statements_as
    {
        return Err(unsupported());
    }
    let name = trigger_name(b, &t.name)?;
    let mut events = Vec::new();
    for event in &t.events {
        let event = match event {
            Event::Insert => TriggerEvent::Insert,
            Event::Update(cols) if cols.is_empty() => TriggerEvent::Update,
            Event::Delete => TriggerEvent::Delete,
            _ => return Err(unsupported()),
        };
        if events.contains(&event) {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "duplicate trigger events specified"));
        }
        events.push(event);
    }
    if events.is_empty() {
        return Err(unsupported());
    }
    let table = b.qual(&t.table_name)?;
    super::types::check_database(b, &table)?;
    let relation = b.env.resolve_relation(table.schema.as_deref(), &table.name)?.oid;
    let body = t.exec_body.as_ref().ok_or_else(unsupported)?;
    if body.func_desc.args.as_ref().is_some_and(|args| !args.is_empty()) {
        return Err(unsupported());
    }
    let function_name = b.qual(&body.func_desc.name)?;
    super::types::check_database(b, &function_name)?;
    let function = b.env.function_candidates(function_name.schema.as_deref(), &function_name.name)?
        .into_iter()
        .filter(|f| f.arg_types.is_empty())
        .min_by_key(|f| f.path_pos)
        .ok_or_else(|| PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {}() does not exist", body.func_desc.name)))?;
    if function.ret != pgarbor_types::oids::TRIGGER {
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("function {} must return type trigger", body.func_desc.name)));
    }
    Ok(BoundStatement::CreateTrigger(Trigger { oid: 0, relation, function: function.oid, name, events }))
}

fn bind_drop_trigger(b: &mut Binder<'_>, t: &sqlparser::ast::DropTrigger) -> Result<BoundStatement> {
    let table_name = t.table_name.as_ref().ok_or_else(|| PgError::unimplemented("SQL-04", "DROP TRIGGER without ON"))?;
    let table = b.qual(table_name)?;
    super::types::check_database(b, &table)?;
    let name = trigger_name(b, &t.trigger_name)?;
    if t.option == Some(sqlparser::ast::ReferentialAction::Cascade) {
        return Err(PgError::unimplemented("SQL-04", "DROP TRIGGER variant"));
    }
    let relation = match b.env.resolve_relation(table.schema.as_deref(), &table.name) {
        Ok(rel) => Some(rel.oid),
        Err(e) if t.if_exists && matches!(e.sqlstate.code(), "42P01" | "3F000") => None,
        Err(e) => return Err(e),
    };
    Ok(BoundStatement::DropTrigger { relation, table: table_name.to_string(), name, if_exists: t.if_exists })
}
