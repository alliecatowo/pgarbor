//! Prepared statements and the plan cache (lease API-11). PG: `commands/prepare.c`,
//! `utils/cache/plancache.c`.
//!
//! ## Store
//! [`PreparedStore`] holds named statements plus the unnamed one (name `""`). Protocol-level `Parse` and
//! SQL `PREPARE` share the namespace (`from_sql` distinguishes them for `pg_prepared_statements`).
//! SQL `PREPARE name [(types)] AS stmt` creates a named statement (`prepare_sql`); DEALLOCATE removes
//! (`DEALLOCATE ALL`, `DISCARD ALL`/`PLANS` clear). Error texts: `prepared statement "x" already exists`
//! (42P05), `prepared statement "x" does not exist` (26000).
//!
//! ## Parse-time work (`prepare_statement`)
//! `parse(text)`: exactly one statement or none; more than one -> 42601 `cannot insert multiple commands
//! into a prepared statement`. Bind it NOW with `declared` types (client `paramTypes`, 0 = infer) inside
//! the current (implicit) transaction so errors surface at Parse time (42P01, 42703, 42P18...). Store:
//! final `param_types`, result `columns` (`BoundStatement::result_columns()` via `column_infos`), the
//! bound statement and the catalog version it was bound against.
//!
//! ## Revalidation and plans (`ensure_current`)
//! Called before every execution: refresh the env (`refresh_env`); if the snapshot differs from the one
//! the statement was bound against AND `catalog::invalidation::plan_is_stale(deps, &inv, old, new)` (deps =
//! the cached plan's `Plan::deps`, or all-true if no plan) re-bind from `raw` (same declared types) and drop
//! the cached plan. The same happens when the resolved search path changed (`SET search_path`, `SET ROLE`,
//! a schema or a grant came or went), as names may now mean something else, and when the role or `row_security`
//! changed and the statement uses a table with row-level security; such a statement is also re-bound after any
//! catalog change. If the new result columns differ in count or type from the old ones:
//! 0A000 `cached plan must not change result type` (only if the client already received a
//! RowDescription, i.e. always for protocol statements; SQL PREPARE statements re-describe silently).
//! Plan choice: the first 5 executions use CUSTOM plans (`param_values = Some(values)`), then the GENERIC
//! plan (`param_values = None`, cached in `generic_plan`, rebuilt on invalidation) - simplification of
//! PG's cost comparison (`plan_cache_mode = auto`); `force_custom_plan`/`force_generic_plan` honor the GUC
//! `plan_cache_mode`. Counters feed `pg_prepared_statements.generic_plans/custom_plans`.
//!
//! ## SQL EXECUTE (`exec_sql_execute`)
//! `BoundExecute{name, args}`: look up the statement, coerce `args` to its parameter types
//! (`pgarbor_sql::binder::utility::coerce_execute_args`, wrong count: 42601 `wrong number of parameters
//! for prepared statement "x"` DETAIL `Expected 2 parameters but got 1.`), evaluate them (constant
//! expressions via `pgarbor_exec::eval::eval_standalone` in a `with_exec` context), then run through
//! the common path (`run_prepared`) and return its `StatementResult` with the INNER statement's tag
//! (`EXECUTE` itself has no tag of its own: PG returns the inner command's tag, e.g. `SELECT 1`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use pgarbor_catalog::{CatalogEnv, CatalogSnapshot, CatalogVersion, ResolvedSearchPath};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_exec::context::{PlAnalysis, PlSqlCachedPlan, PlStatementKey};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_plan::context::PlannedSizes;
use pgarbor_plan::plan::Plan;
use pgarbor_sql::ir::{BoundPrepare, BoundStatement};
use pgarbor_sql::parser::cursor::{parse_simple_client, SimpleStatement};
use pgarbor_sql::{Lexing, RawStatement};
use pgarbor_types::TypeId;
#[cfg(test)]
use pgarbor_types::Datum;

use crate::run_stmt::{statement_needs_snapshot, statement_reads_in_passing, MAX_CATALOG_ATTEMPTS};
use crate::session::Session;
use crate::txn_block::{allowed_in_failed_block, BlockState};
use crate::types::ColumnInfo;

#[path = "prepared_exec.rs"]
mod exec;

/// A role and its `row_security` setting: what row-level security adds to a statement depends on both.
pub(crate) type PlanRole = (Oid, bool);

fn plan_role(env: &CatalogEnv, depends_on_role: bool) -> Option<PlanRole> {
    depends_on_role.then(|| (env.current_user(), env.row_security()))
}

/// One prepared statement (module docs).
// CONTRACT
/// A plan kept for later executions, and the table sizes it was made with.
#[derive(Clone, Debug)]
pub struct GenericPlan {
    pub plan: Rc<Plan>,
    pub sizes: Rc<PlannedSizes>,
    /// The role the plan is made for, if it is good for no other (PG `CachedPlan.planRoleId`, which leaves
    /// `row_security` out).
    pub(crate) role: Option<Oid>,
}

#[derive(Clone, Debug)]
pub struct PreparedStatement {
    pub name: String,
    /// Statement text (what `pg_prepared_statements.statement` shows).
    pub text: String,
    /// `None` for an empty query.
    pub raw: Option<RawStatement>,
    /// A cursor command as read at Parse time, under the lexing settings of that moment.
    pub(crate) cursor: Option<Rc<SimpleStatement>>,
    /// Parameter types declared by the client (`unknown` / OID 0 entries are inferred).
    pub declared: Vec<TypeId>,
    /// Final parameter types.
    pub param_types: Vec<TypeId>,
    /// Result description, `None` = NoData.
    pub columns: Option<Vec<ColumnInfo>>,
    pub bound: Option<BoundStatement>,
    /// The views `bound` reads, which each execution locks.
    pub(crate) views: Vec<pgarbor_common::Oid>,
    pub catalog_version: CatalogVersion,
    pub generic_plan: Option<GenericPlan>,
    /// Cached cost of the generic plan (`cached_plan_cost(plan, false)`), or `None` if unknown.
    pub(crate) generic_cost: Option<f64>,
    pub from_sql: bool,
    /// timestamptz us when prepared.
    pub prepare_time: i64,
    pub generic_plans: i64,
    pub custom_plans: i64,
    /// Cumulative cost of custom plans built so far (including planner overhead).
    pub(crate) total_custom_cost: f64,
    /// Precomputed `pgarbor_sql::jumble::query_id` for plannable statements.
    pub(crate) query_id: Option<i64>,
    /// Search path the statement was last bound with (PG `CachedPlanSource.search_path`).
    pub(crate) bound_path: ResolvedSearchPath,
    /// Whether `session_replication_role` was `replica` when the statement was last bound: rule firing
    /// depends on it (`R` and `O` rules), so a change of role rebinds the statement (PG re-plans then).
    pub(crate) bound_replica: bool,
    /// The role the statement was last bound for, if row-level security made a difference (PG
    /// `CachedPlanSource.rewriteRoleId`, `rewriteRowSecurity`).
    pub(crate) bound_role: Option<PlanRole>,
    /// Catalog snapshot the statement was last bound against: the old side of
    /// `invalidation::diff` in `ensure_current`. Maintained only by this module.
    pub(crate) bound_snapshot: Option<CatalogSnapshot>,
}

/// Named statements + the unnamed one.
#[derive(Debug, Default)]
pub struct PreparedStore {
    pub(crate) named: HashMap<String, PreparedStatement>,
    pub(crate) unnamed: Option<PreparedStatement>,
    /// The catalog snapshot changed since the statements were last validated (set by
    /// `ctx_build::refresh_env`, cleared by `ensure_current` after revalidation).
    pub(crate) invalidated: bool,
    /// `PREPARE` run by a function, to be stored once the running statement ends.
    pub(crate) queued: RefCell<Vec<BoundPrepare>>,
    /// Names a function has deallocated, to be removed (before `queued` is stored) once the running
    /// statement ends.
    pub(crate) dropped: RefCell<HashSet<String>>,
    /// Set by `DISCARD PLANS` inside SPI so `with_exec` drops cached generic plans once `&mut self`
    /// is free again.
    pub(crate) plans_discarded: std::cell::Cell<bool>,
    /// PL/pgSQL statements analysed so far.
    pub(crate) plpgsql: RefCell<HashMap<PlStatementKey, PlAnalysis>>,
    /// Non-inlined SQL function statement plans cached across calls.
    pub(crate) plsql_plans: RefCell<HashMap<PlStatementKey, PlSqlCachedPlan>>,
}

impl PreparedStore {
    pub fn get(&self, name: &str) -> Option<&PreparedStatement> {
        if name.is_empty() {
            self.unnamed.as_ref()
        } else {
            self.named.get(name)
        }
    }
    pub fn get_mut(&mut self, name: &str) -> Option<&mut PreparedStatement> {
        if name.is_empty() {
            self.unnamed.as_mut()
        } else {
            self.named.get_mut(name)
        }
    }
    /// Insert/replace; named duplicates must be rejected by the caller (42P05).
    pub fn put(&mut self, ps: PreparedStatement) {
        if ps.name.is_empty() {
            self.unnamed = Some(ps);
        } else {
            self.named.insert(ps.name.clone(), ps);
        }
    }
    pub fn remove(&mut self, name: &str) -> Option<PreparedStatement> {
        if name.is_empty() {
            self.unnamed.take()
        } else {
            self.named.remove(name)
        }
    }
    pub fn clear(&mut self) {
        self.named.clear();
        self.unnamed = None;
        self.queued.get_mut().clear();
        self.dropped.get_mut().clear();
        self.plans_discarded.set(false);
        self.plpgsql.get_mut().clear();
        self.plsql_plans.get_mut().clear();
    }
    /// Names of named statements, sorted.
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.named.keys().cloned().collect();
        v.sort();
        v
    }
    /// Remember that the catalog snapshot changed (`refresh_env` calls this; `ensure_current` then
    /// revalidates each statement with `plan_is_stale`).
    pub fn note_invalidation(&mut self) {
        self.invalidated = true;
    }
    /// True if a catalog change has not been revalidated yet.
    pub fn is_invalidated(&self) -> bool {
        self.invalidated
    }
    /// Drop cached generic plans (DISCARD PLANS, DDL invalidation).
    pub fn drop_plans(&mut self) {
        self.plans_discarded.set(false);
        self.plpgsql.get_mut().clear();
        self.plsql_plans.get_mut().clear();
        for ps in self.named.values_mut() {
            ps.generic_plan = None;
            ps.generic_cost = None;
        }
        if let Some(u) = self.unnamed.as_mut() {
            u.generic_plan = None;
            u.generic_cost = None;
        }
    }
}

/// 26000 `prepared statement "x" does not exist`.
pub(crate) fn missing_statement(name: &str) -> PgError {
    let message = if name.is_empty() {
        "unnamed prepared statement does not exist".to_string()
    } else {
        format!("prepared statement \"{name}\" does not exist")
    };
    PgError::new(SqlState::INVALID_SQL_STATEMENT_NAME, message)
}

/// 42P05 `prepared statement "x" already exists`.
pub(crate) fn duplicate_statement(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_PREPARED_STATEMENT, format!("prepared statement \"{name}\" already exists"))
}

/// Parse the text of a statement to prepare: none = empty query (`None`), one = `Some`, more = 42601.
pub(crate) fn parse_prepared_text(text: &str, lexing: Lexing, warnings: &mut Vec<PgError>) -> Result<Option<RawStatement>> {
    let mut stmts = pgarbor_sql::parse_client(text, lexing, warnings)?;
    if stmts.len() > 1 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement"));
    }
    Ok(stmts.pop())
}

/// The cursor command `text` consists of (DECLARE, FETCH, MOVE, CLOSE), which the session runs itself
/// rather than through the binder.
pub(crate) fn cursor_command(text: &str, lexing: Lexing, warnings: &mut Vec<PgError>) -> Result<Option<SimpleStatement>> {
    if !starts_cursor_command(text) {
        return Ok(None);
    }
    let mut statements = parse_simple_client(text, lexing, warnings)?;
    if statements.len() > 1 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement"));
    }
    Ok(statements.pop().filter(|s| !matches!(s, SimpleStatement::Ordinary(_))))
}

/// Whether the first word of `text`, after blanks and comments, starts a cursor command.
fn starts_cursor_command(text: &str) -> bool {
    let mut rest = text.trim_start();
    loop {
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, tail)| tail).trim_start();
        } else if rest.starts_with("/*") {
            let mut depth = 0usize;
            let mut end = rest.len();
            let mut i = 0;
            while let Some(pair) = rest.as_bytes().get(i..i + 2) {
                match pair {
                    b"/*" => depth += 1,
                    b"*/" => depth -= 1,
                    _ => {
                        i += 1;
                        continue;
                    }
                }
                i += 2;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            rest = rest[end..].trim_start();
        } else {
            break;
        }
    }
    let word: String = rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    ["DECLARE", "FETCH", "MOVE", "CLOSE"].iter().any(|k| word.eq_ignore_ascii_case(k))
}

impl PreparedStatement {
    /// Whether `choose_custom_plan` selects a generic plan under `mode`.
    pub(crate) fn uses_generic(&self, mode: &str) -> bool {
        !crate::plancache::choose_custom_plan(
            mode,
            self.param_types.len(),
            self.custom_plans,
            self.total_custom_cost,
            self.generic_cost,
        )
    }
}

/// Precomputed query ID for plannable statements (`pg_stat_activity.query_id`).
pub(crate) fn statement_query_id(stmt: Option<&BoundStatement>) -> Option<i64> {
    let stmt = stmt?;
    matches!(
        stmt,
        BoundStatement::Query(_)
            | BoundStatement::Insert(_)
            | BoundStatement::Update(_)
            | BoundStatement::Delete(_)
            | BoundStatement::Merge(_)
    )
    .then(|| pgarbor_sql::jumble::query_id(stmt))
}

/// True when a client that already received a RowDescription would see a different row shape
/// (PG `equalRowTypes`: column count, type and typmod).
fn row_type_changed(old: &[ColumnInfo], new: &[ColumnInfo]) -> bool {
    old.len() != new.len()
        || old.iter().zip(new.iter()).any(|(o, n)| o.type_oid != n.type_oid || o.type_mod != n.type_mod)
}

/// The static command name used in 25006 messages for an executed statement.
fn command_name(stmt: &BoundStatement) -> &'static str {
    match stmt {
        BoundStatement::Query(_) => "SELECT",
        BoundStatement::Insert(_) => "INSERT",
        BoundStatement::Update(_) => "UPDATE",
        BoundStatement::Delete(_) => "DELETE",
        BoundStatement::Merge(_) => "MERGE",
        BoundStatement::CreateTableAs(_) => "CREATE TABLE AS",
        _ => "EXECUTE",
    }
}

impl Session {
    /// Parse, bind and store a statement under `name` (module docs, "Parse-time work"). Replaces the
    /// unnamed statement silently; a duplicate NAMED statement is 42P05.
    pub(crate) fn prepare_statement(&mut self, name: &str, text: &str, declared: &[TypeId], from_sql: bool) -> Result<()> {
        if !name.is_empty() && self.prepared.get(name).is_some() {
            return Err(duplicate_statement(name));
        }
        let mut warnings = Vec::new();
        let command = cursor_command(text, self.lexing(), &mut warnings);
        if !from_sql {
            self.pending_notices.append(&mut warnings);
        }
        if let Some(command) = command? {
            return self.prepare_cursor_command(name, text, command, declared, from_sql);
        }
        let stmt_log = self.stmt_log_config();
        let parse_t0 = stmt_log.log_parser_stats.then(pgarbor_common::time::Instant::now);
        let raw = parse_prepared_text(text, self.lexing(), &mut warnings);
        if let Some(t0) = parse_t0
            && raw.is_ok()
        {
            stmt_log.log_phase_stats(&self.db, "PARSER STATISTICS", t0.elapsed().as_secs_f64() * 1000.0);
        }
        // SQL PREPARE's text was already lexed, and warned about, with its query string.
        if !from_sql {
            self.pending_notices.append(&mut warnings);
        }
        let raw = raw?;
        if stmt_log.debug_print_parse
            && let Some(r) = raw.as_ref()
        {
            stmt_log.log_debug_tree(&self.db, "parse tree", &r.parsed);
        }
        if self.block == BlockState::Failed {
            // PG checks the failed block before analysis: only the exit statements get through.
            if !self.failed_block_accepts(raw.as_ref(), declared)? {
                return Err(pgarbor_core::error::in_failed_transaction());
            }
        }
        let mut attempt = 0;
        self.forget_kept_members();
        let (env, bound, param_types, columns, notices, bound_role, views) = loop {
            attempt += 1;
            if let Some(txn) = self.txn.as_mut().filter(|_| self.block != BlockState::Failed) {
                if raw.as_ref().is_some_and(statement_needs_snapshot) {
                    txn.begin_statement()?;
                } else if raw.as_ref().is_some_and(statement_reads_in_passing) {
                    txn.begin_passing_statement()?;
                }
            }
            let env = self.refresh_env();
            if let Some(txn) = self.txn.as_mut() {
                txn.end_passing_statement();
            }
            let env = env?;
            let Some(r) = raw.as_ref() else { break (env, None, Vec::new(), None, Vec::new(), None, Vec::new()) };
            let mut lost = Vec::new();
            let bind_t0 = stmt_log.log_parser_stats.then(pgarbor_common::time::Instant::now);
            let bound = self.bind_context(&env, declared.to_vec()).and_then(|ctx| pgarbor_sql::bind_keeping_notices(r, &ctx, &mut lost));
            if let Some(t0) = bind_t0
                && bound.is_ok()
            {
                stmt_log.log_phase_stats(&self.db, "PARSE ANALYSIS STATISTICS", t0.elapsed().as_secs_f64() * 1000.0);
            }
            self.pending_notices.append(&mut lost);
            if bound.is_err() {
                self.check_lock_table_block(r)?;
                self.check_refresh_read_only(r)?;
            }
            let out = bound?;
            if stmt_log.debug_print_rewritten {
                stmt_log.log_debug_tree(&self.db, "rewritten parse tree", &out.statement);
            }
            match self.lock_prepared(&out.statement) {
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) => continue,
                locked => locked?,
            }
            let columns = self.describe_columns(&env, &out.statement)?;
            let role = plan_role(&env, out.depends_on_role);
            break (env, Some(out.statement), out.param_types, columns, out.notices, role, out.views);
        };
        self.pending_notices.extend(notices);
        let catalog_version = env.snapshot().version();
        let bound_snapshot = Some(env.snapshot().clone());
        let bound_path = env.path().clone();
        let bound_replica = env.replica_role();
        let prepare_time = self.statement_timestamp()?;
        let query_id = statement_query_id(bound.as_ref());
        self.prepared.put(PreparedStatement {
            views,
            name: name.to_string(),
            text: text.to_string(),
            raw,
            cursor: None,
            declared: declared.to_vec(),
            param_types,
            columns,
            bound,
            catalog_version,
            generic_plan: None,
            generic_cost: None,
            from_sql,
            prepare_time,
            generic_plans: 0,
            custom_plans: 0,
            total_custom_cost: 0.0,
            query_id,
            bound_path,
            bound_replica,
            bound_role,
            bound_snapshot,
        });
        Ok(())
    }

    /// Store a cursor command. DECLARE takes its parameter types from the cursor's query; FETCH
    /// describes the rows of its cursor.
    fn prepare_cursor_command(
        &mut self,
        name: &str,
        text: &str,
        command: SimpleStatement,
        declared: &[TypeId],
        from_sql: bool,
    ) -> Result<()> {
        if self.block == BlockState::Failed {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        let mut param_types = declared.to_vec();
        let mut columns = None;
        match &command {
            SimpleStatement::Declare { query, .. } => {
                if let Some(txn) = self.txn.as_mut() {
                    txn.begin_statement()?;
                }
                let env = self.refresh_env()?;
                let ctx = self.bind_context(&env, declared.to_vec())?;
                param_types = pgarbor_sql::bind(query, &ctx)?.param_types;
            }
            SimpleStatement::Read { name: cursor, moving: false, .. } => columns = self.cursor_columns(cursor)?,
            _ => {}
        }
        let env = self.refresh_env()?;
        let prepare_time = self.statement_timestamp()?;
        self.prepared.put(PreparedStatement {
            views: Vec::new(),
            name: name.to_string(),
            text: text.to_string(),
            raw: None,
            cursor: Some(Rc::new(command)),
            declared: declared.to_vec(),
            param_types,
            columns,
            bound: None,
            catalog_version: env.snapshot().version(),
            generic_plan: None,
            generic_cost: None,
            from_sql,
            prepare_time,
            generic_plans: 0,
            custom_plans: 0,
            total_custom_cost: 0.0,
            query_id: None,
            bound_path: env.path().clone(),
            bound_replica: env.replica_role(),
            bound_role: None,
            bound_snapshot: Some(env.snapshot().clone()),
        });
        Ok(())
    }

    /// True when a Parse in a failed block may proceed: the text binds to COMMIT, ROLLBACK or ROLLBACK TO
    /// SAVEPOINT (or is empty). A bind error counts as not accepted, so the failed-block error wins, as in
    /// PG, which does not analyze the text of a rejected statement.
    fn failed_block_accepts(&mut self, raw: Option<&RawStatement>, declared: &[TypeId]) -> Result<bool> {
        let Some(raw) = raw else {
            return Ok(true);
        };
        let env = self.refresh_env()?;
        let bound = self.bind_context(&env, declared.to_vec()).and_then(|ctx| pgarbor_sql::bind(raw, &ctx));
        Ok(bound.is_ok_and(|out| allowed_in_failed_block(&out.statement)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::types::SessionOptions;

    fn stub(name: &str) -> PreparedStatement {
        PreparedStatement {
            views: Vec::new(),
            name: name.to_string(),
            text: format!("SELECT {name}"),
            raw: None,
            cursor: None,
            declared: Vec::new(),
            param_types: Vec::new(),
            columns: None,
            bound: None,
            catalog_version: CatalogVersion::default(),
            generic_plan: None,
            generic_cost: None,
            from_sql: false,
            prepare_time: 0,
            generic_plans: 0,
            custom_plans: 0,
            total_custom_cost: 0.0,
            query_id: None,
            bound_path: ResolvedSearchPath::default(),
            bound_replica: false,
            bound_role: None,
            bound_snapshot: None,
        }
    }

    fn col(type_oid: Oid, type_mod: i32) -> ColumnInfo {
        ColumnInfo {
            name: "a".to_string(),
            type_oid,
            type_mod,
            type_len: 4,
            table_oid: 0,
            column_attnum: 0,
            record_shape: -1,
        }
    }

    #[test]
    fn store_put_get_remove_names_clear() {
        let mut store = PreparedStore::default();
        store.put(stub("b"));
        store.put(stub("a"));
        store.put(stub(""));
        assert!(store.get("a").is_some());
        assert!(store.get("").is_some());
        assert!(store.get("zz").is_none());
        assert_eq!(store.names(), vec!["a".to_string(), "b".to_string()]);
        assert!(store.remove("a").is_some());
        assert!(store.remove("a").is_none());
        assert_eq!(store.names(), vec!["b".to_string()]);
        assert!(store.remove("").is_some());
        store.clear();
        assert!(store.names().is_empty());
        assert!(store.get("").is_none());
    }

    #[test]
    fn store_invalidation_flag() {
        let mut store = PreparedStore::default();
        assert!(!store.is_invalidated());
        store.note_invalidation();
        assert!(store.is_invalidated());
    }

    #[test]
    fn statement_errors_carry_pg_sqlstates() {
        let missing = missing_statement("p");
        assert_eq!(missing.sqlstate.code(), "26000");
        assert_eq!(missing.message, "prepared statement \"p\" does not exist");
        let dup = duplicate_statement("p");
        assert_eq!(dup.sqlstate.code(), "42P05");
        assert_eq!(dup.message, "prepared statement \"p\" already exists");
    }

    #[test]
    fn plan_choice_follows_auto_rules_and_force_settings() {
        let wants_generic = |mode, custom_plans, param_count| {
            !crate::plancache::choose_custom_plan(mode, param_count, custom_plans, 0.0, None)
        };
        assert!(wants_generic("auto", 0, 0));
        assert!(!wants_generic("auto", 0, 1));
        assert!(!wants_generic("auto", 4, 1));
        assert!(wants_generic("auto", 5, 1));
        assert!(!wants_generic("force_custom_plan", 9, 1));
        assert!(wants_generic("force_generic_plan", 0, 1));
    }

    #[test]
    fn row_shape_changes_are_detected() {
        let same = vec![col(23, -1)];
        assert!(!row_type_changed(&same, &[col(23, -1)]));
        assert!(row_type_changed(&same, &[]));
        assert!(row_type_changed(&same, &[col(25, -1)]));
        assert!(row_type_changed(&same, &[col(23, 4)]));
        assert!(!row_type_changed(&[], &[]));
    }

    #[test]
    fn command_names_for_read_only_messages() {
        assert_eq!(command_name(&BoundStatement::Empty), "EXECUTE");
    }

    #[test]
    fn cursor_commands_prepare_and_execute_over_the_extended_path() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("BEGIN; DECLARE c CURSOR FOR SELECT 1").unwrap();
        let described = s.prepare("f", "-- next\nfetch c", &[]).unwrap();
        assert_eq!(described.columns.map(|c| c.len()), Some(1));
        assert_eq!(s.execute_prepared("f", &[]).unwrap().rows().len(), 1);
        assert!(cursor_command("SELECT 1", Lexing::default(), &mut Vec::new()).unwrap().is_none());
    }

    #[test]
    fn cursor_commands_are_lexed_once_under_the_settings_at_parse_time() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("SET standard_conforming_strings = off; SET escape_string_warning = off; BEGIN").unwrap();
        s.prepare("d", r"DECLARE c CURSOR FOR SELECT 'a\'b'", &[]).unwrap();
        // Bind and Execute run what Parse read, whatever the settings are by then.
        s.simple_query("SET standard_conforming_strings = on").unwrap();
        s.execute_prepared("d", &[]).unwrap();
        s.prepare("f", "FETCH c", &[]).unwrap();
        assert_eq!(s.execute_prepared("f", &[]).unwrap().rows()[0][0], Datum::text("a'b"));
    }

    #[test]
    fn rule_actions_take_new_star_notify_and_a_with_list() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        for sql in [
            "CREATE TABLE t (a int)",
            "CREATE TABLE l (a int)",
            "CREATE RULE n AS ON INSERT TO t DO ALSO NOTIFY x",
            "CREATE RULE r AS ON INSERT TO t DO INSTEAD INSERT INTO l VALUES (new.*)",
            "DROP RULE n ON t",
            "WITH w AS (SELECT 7 AS v) INSERT INTO t SELECT v FROM w",
        ] {
            let out = s.simple_query(sql).expect(sql);
            assert!(!out.is_empty(), "{sql}");
        }
        let out = s.simple_query("SELECT a FROM l").unwrap();
        assert_eq!(out.last().unwrap().result.rows().len(), 1);
    }

    #[test]
    fn parse_prepared_text_counts_statements() {
        assert!(parse_prepared_text("", Lexing::default(), &mut Vec::new()).unwrap().is_none());
        assert!(parse_prepared_text("SELECT 1", Lexing::default(), &mut Vec::new()).unwrap().is_some());
        let err = parse_prepared_text("SELECT 1; SELECT 2", Lexing::default(), &mut Vec::new()).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "cannot insert multiple commands into a prepared statement");
    }

    #[test]
    fn sql_prepare_execute_returns_inner_tag() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("PREPARE p AS SELECT $1::int").unwrap();
        let out = s.simple_query("EXECUTE p(5)").unwrap();
        let last = out.last().unwrap();
        assert_eq!(last.result.tag(), "SELECT 1");
        assert_eq!(last.result.rows().len(), 1);
    }

    #[test]
    fn duplicate_sql_prepare_is_42p05() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("PREPARE p AS SELECT 1").unwrap();
        let err = s.simple_query("PREPARE p AS SELECT 1").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P05");
        let err = s.simple_query("EXECUTE nope").unwrap_err();
        assert_eq!(err.sqlstate.code(), "26000");
    }
}
