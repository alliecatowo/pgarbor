//! Portals, row limits, suspension and value encoding (lease API-12, north-star).
//! PG: `tcop/pquery.c` (`PortalRun`, `PortalRunSelect`, `FillPortalStore`), `tcop/postgres.c`
//! (`exec_bind_message`, `exec_execute_message`), `access/common/printtup.c`.
//!
//! ## Portal
//! A [`Portal`] binds a prepared statement to parameter values and result format codes
//! (`extended::bind`). Execution is lazy: nothing runs at Bind (except planning), the first `Execute` runs
//! the statement.
//! * Plannable statements (queries, DML): the first Execute opens a `pgarbor_exec::PlanStream`
//!   (`open_plan` inside `with_exec`) stored in `PortalState::Streaming`; each Execute pulls up to
//!   `max_rows` rows (`0` = all) with `PlanStream::fetch`; `stream.is_done()` -> `PortalStatus::Complete{tag:
//!   stream.command_tag()}` else `Suspended` (PortalSuspended; the next Execute continues).
//!   DML without RETURNING performs all its work on the first Execute and completes immediately.
//! * Other statements (DDL, utility, SHOW, session statements): run once through `run_statement`-style
//!   execution; a result with rows is buffered (`PortalState::Buffered`) and served in `max_rows` chunks.
//! * `Execute` on a completed portal returns zero rows and `Complete{tag}` again (PG raises nothing for
//!   re-executing a finished portal).
//! * All portals die at transaction end (`PortalStore::clear` from commit/abort); the unnamed portal is
//!   replaced by the next Bind. Dropping a `Streaming` portal just drops its operators.
//! * A suspended portal keeps the TRANSACTION open: the session stays in the implicit block (pipelining)
//!   until Sync.
//!
//! ## Encoding
//! [`Session::encode_value`] encodes one datum for the wire: text format = `pgarbor_types::io::output`
//! under the session `IoConfig` (`IoCtx` from the live env); binary = `io::send`. NULL -> `None`.
//! [`Session::encode_row`] applies per-column formats from `formats` with PG's rule: empty list = all
//! text, one entry = all columns, else one per column (mismatch 08P01 `bind message has N result formats
//! but query has M columns`). [`Session::decode_param`] is the inverse for Bind parameters
//! (`io::input` / `io::recv` with the parameter's type).
//! The IoCtx needs a catalog env: when no transaction snapshot exists use `self.env` (last known).
//!
//! ## Implementation notes (API-12)
//! * Only `BoundStatement::Query` with a bind-time plan streams through `PlanStream`. Every other statement
//!   (DML, DDL, session statements) runs once from the tree parsed at Parse through `run_statement`,
//!   so it gets the full statement pipeline (activity, snapshot, catalog retry, COPY channel). Its
//!   result is buffered and served in `max_rows` chunks; DML therefore completes on the first Execute.
//! * Completion follows PG `PortalRunSelect` (`pquery.c`): the portal is at its end only when a fetch
//!   returns fewer rows than requested, so `Execute(1)` over 3 rows yields Suspended, Suspended,
//!   Suspended, then Complete `SELECT 3` with zero rows.
//! * The portal is taken out of the store while it runs, so `with_exec(&mut self)` can borrow the session.
//!   An error during Execute leaves the portal `Done` with an empty tag; the transaction is aborted by the
//!   caller, which also clears the portal store.
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::{cursors, PlanStream};
use pgarbor_plan::plan::{Plan, PlanKind};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::parser::cursor::SimpleStatement;
use pgarbor_sql::RawStatement;
use pgarbor_types::context::RegKind;
use pgarbor_types::io;
use pgarbor_types::registry;
use pgarbor_types::text::encoding::TextCodec;
use pgarbor_types::{Datum, IoConfig, IoCtx, TypeEnv, TypeId};

use crate::run_stmt::ParamValues;
use crate::session::Session;
use crate::types::{ColumnInfo, EncodedRow, FormatCode, PortalOutput, PortalStatus};

#[path = "portal_exec.rs"]
mod portal_exec;
#[path = "portal_cursor.rs"]
mod portal_cursor;
#[cfg(test)]
#[path = "portal_tests.rs"]
mod tests;

/// Execution state of a portal.
pub enum PortalState {
    /// Bound, not started.
    Ready,
    /// A running plan (queries and DML).
    Streaming(Box<PlanStream>),
    /// Rows already produced (utility statements with a result set), not yet delivered.
    Buffered { rows: std::collections::VecDeque<Vec<Datum>>, tag: String },
    /// Finished; the tag is kept for repeated Execute.
    Done { tag: String },
}

/// A bound statement ready to run (module docs).
pub struct Portal {
    pub name: String,
    pub stmt_name: String,
    pub text: String,
    /// The statement's cursor command, when it is one.
    pub(crate) cursor: Option<Rc<SimpleStatement>>,
    pub statement: Option<BoundStatement>,
    pub(crate) views: Vec<pgarbor_common::Oid>,
    pub plan: Option<Rc<Plan>>,
    pub params: ParamValues,
    pub result_formats: Vec<FormatCode>,
    pub columns: Option<Vec<ColumnInfo>>,
    pub state: PortalState,
    /// Number of savepoints open when the portal was bound.
    pub(crate) depth: usize,
    /// The tree parsed at Parse (the lexing settings may differ by the time of Execute), run by a statement
    /// without a plan. `None` for an empty query.
    pub(crate) raw: Option<RawStatement>,
    /// The statement is the query of a SQL PREPARE, which `raw` holds whole.
    from_sql: bool,
    /// The catalog that `plan` was made with.
    bound_with: Option<CatalogSnapshot>,
    /// Precomputed `pgarbor_sql::jumble::query_id` for plannable statements.
    pub(crate) query_id: Option<i64>,
}

/// Open portals by name (`""` = unnamed).
#[derive(Default)]
pub struct PortalStore {
    pub(crate) map: HashMap<String, Portal>,
    /// The open savepoints: a portal goes with the one it was opened in.
    savepoints: Vec<String>,
}

impl PortalStore {
    pub fn get(&self, name: &str) -> Option<&Portal> {
        self.map.get(name)
    }
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Portal> {
        self.map.get_mut(name)
    }
    pub fn insert(&mut self, p: Portal) {
        self.map.insert(p.name.clone(), p);
    }
    pub fn remove(&mut self, name: &str) -> Option<Portal> {
        self.map.remove(name)
    }
    /// The portals of a transaction that ends.
    pub fn clear(&mut self) {
        self.map.clear();
        self.savepoints.clear();
    }
    pub fn contains(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    pub(crate) fn begin_savepoint(&mut self, name: &str) {
        self.savepoints.push(name.to_owned());
    }

    /// `RELEASE name`, or `ROLLBACK TO name`, which closes the portals opened since.
    pub(crate) fn end_savepoint(&mut self, name: &str, rollback: bool) {
        if let Some(i) = self.savepoints.iter().rposition(|s| s == name) {
            self.savepoints.truncate(i + usize::from(rollback));
            self.map.retain(|_, p| {
                if p.depth > i {
                    if rollback { return false; }
                    p.depth = i;
                }
                true
            });
        }
    }

    pub(crate) fn depth(&self) -> usize {
        self.savepoints.len()
    }
}

/// [`pgarbor_exec::context::EngineServices::session_key`] of this session: no other live session shares its state.
pub(crate) fn session_key(shared: &std::sync::Arc<pgarbor_core::session::SessionShared>) -> pgarbor_exec::context::SessionKey {
    std::sync::Arc::as_ptr(shared) as usize
}

/// What `DECLARE` gets of the query it opens.
#[derive(Default)]
pub(crate) struct DeclaredQuery {
    pub(crate) columns: Vec<pgarbor_plan::plan::ColumnDesc>,
    pub(crate) source: Option<cursors::Source>,
    /// Its plan can be read backwards.
    pub(crate) backward: bool,
}

// ---------------------------------------------------------------------------------------------
// Pure helpers (no session needed; covered by the unit tests below)
// ---------------------------------------------------------------------------------------------

/// Completion status for a command tag: an empty tag is an empty query (EmptyQueryResponse).
fn status_for(tag: &str) -> PortalStatus {
    if tag.is_empty() {
        PortalStatus::Empty
    } else {
        PortalStatus::Complete { tag: tag.to_string() }
    }
}

/// The command tag of a run that returns no rows: a trailing row count becomes 0.
fn no_rows_tag(tag: &str) -> String {
    match tag.rsplit_once(' ') {
        Some((command, count)) if count.parse::<u64>().is_ok() => format!("{command} 0"),
        _ => tag.to_string(),
    }
}

/// Command name used in 25006 read-only errors for a streamed plan (`PG CommandCounterIncrement` style
/// names as the executor prints them).
fn plan_command(kind: PlanKind) -> &'static str {
    match kind {
        PlanKind::Select | PlanKind::Populate => "SELECT",
        PlanKind::Insert => "INSERT",
        PlanKind::Update => "UPDATE",
        PlanKind::Delete => "DELETE",
        PlanKind::Merge => "MERGE",
    }
}

fn portal_output(
    rows: Vec<EncodedRow>,
    status: PortalStatus,
    notices: Vec<PgError>,
    param_status: Vec<(String, String)>,
) -> PortalOutput {
    PortalOutput { rows, status, notices, param_status }
}

/// Per-column result formats from the Bind message (PG `exec_bind_message`): empty = all text, one entry
/// = all columns, otherwise exactly one per column.
pub(crate) fn column_formats(ncols: usize, formats: &[FormatCode]) -> Result<Vec<FormatCode>> {
    match formats {
        [] => Ok(vec![FormatCode::Text; ncols]),
        [one] => Ok(vec![*one; ncols]),
        many if many.len() == ncols => Ok(many.to_vec()),
        many => Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("bind message has {} result formats but query has {} columns", many.len(), ncols),
        )),
    }
}

fn codec(ctx: &IoCtx) -> TextCodec {
    TextCodec { client: ctx.config.client_encoding, server: ctx.env.database_text().encoding }
}

/// One datum in the given format; NULL -> `None`.
fn encode_datum(ctx: &IoCtx, ty: TypeId, value: &Datum, format: FormatCode) -> Result<Option<Vec<u8>>> {
    if value.is_null() {
        return Ok(None);
    }
    match format {
        FormatCode::Text => {
            let text = io::output(ctx, ty, value)?;
            Ok(Some(codec(ctx).encode(&text)?.into_owned()))
        },
        FormatCode::Binary => Ok(Some(io::send(ctx, ty, value)?)),
    }
}

/// One DataRow. `formats` must hold one entry per column (see [`column_formats`]).
pub(crate) fn encode_row_with(
    ctx: &IoCtx,
    columns: &[ColumnInfo],
    formats: &[FormatCode],
    row: &[Datum],
) -> Result<EncodedRow> {
    if row.len() != columns.len() || formats.len() != columns.len() {
        return Err(PgError::internal(format!(
            "row has {} values and {} formats but the portal describes {} columns",
            row.len(),
            formats.len(),
            columns.len()
        )));
    }
    let mut out: EncodedRow = Vec::with_capacity(row.len());
    for ((col, value), format) in columns.iter().zip(row.iter()).zip(formats.iter()) {
        let ty = col.value_type();
        out.push(encode_datum(ctx, ty, value, *format)?);
    }
    Ok(out)
}

/// One Bind parameter: `None` bytes = SQL NULL. Text input goes through `io::input`, binary through
/// `io::recv` (both apply the parameter's typmod).
fn decode_with(ctx: &IoCtx, ty: TypeId, bytes: Option<&[u8]>, format: FormatCode) -> Result<Datum> {
    let bytes = match bytes {
        None => return Ok(Datum::Null),
        Some(b) => b,
    };
    match format {
        FormatCode::Binary => io::recv(ctx, ty, bytes),
        FormatCode::Text => {
            let text = codec(ctx).decode(bytes)?;
            io::input(ctx, ty, &text)
        }
    }
}

/// Encoded text output with OIDs of relations and types referenced by `reg*` outputs.
pub type EncodedTextNaming = (Option<Vec<u8>>, Vec<u32>, Vec<u32>);

impl Session {
    /// Type metadata for I/O: the live catalog env when a statement has run, otherwise the builtin
    /// registry (last known env is `self.env`).
    fn type_env(&self) -> &dyn TypeEnv {
        match self.env.as_ref() {
            Some(env) => env as &dyn TypeEnv,
            None => registry::builtin_env() as &dyn TypeEnv,
        }
    }

    /// I/O context for this session: GUC-derived config, and the transaction timestamp when a
    /// transaction exists (so `'now'` input works only inside one).
    fn io_ctx<'a>(&'a self, cfg: &'a IoConfig) -> IoCtx<'a> {
        let now = if self.txn.is_some() { Some(self.txn_timestamp()) } else { None };
        IoCtx { env: self.type_env(), config: cfg, now }
    }

    /// When `stmt_name` is already validated against `self.env` and the current tracked GUC epoch,
    /// returns `Some(plan_cache_mode)` so `open_portal_with_guc` skips a redundant `ensure_current()`
    /// and avoids refreshing `plan_cache_guc_snapshot()` a second time.
    fn portal_stmt_current_mode(
        &self,
        stmt_name: &str,
        cached_guc: Option<&crate::session::PlanCacheGucSnapshot>,
    ) -> Option<&'static str> {
        if self.prepared.is_invalidated() {
            return None;
        }
        let (Some(ps), Some(env)) = (self.prepared.get(stmt_name), self.env.as_ref()) else {
            return None;
        };
        let old_snap = ps.bound_snapshot.as_ref()?;
        if ps.raw.is_none() {
            return Some("auto");
        }
        let owned_guc;
        let guc_snap = match cached_guc {
            Some(g) => g,
            None => {
                owned_guc = self.plan_cache_guc_snapshot();
                &owned_guc
            }
        };
        if guc_snap.discard_caches > 0 || self.env_guc_epoch() != Some(guc_snap.planner_guc_epoch) {
            return None;
        }
        let snap = env.snapshot();
        let current = old_snap.ptr_eq(snap)
            && ps.catalog_version == snap.version()
            && ps.bound_role.is_none()
            && ps.bound_replica == env.replica_role()
            && env.current_user() == self.user_oid
            && env.session_user() == self.session_user_oid
            && env.database() == self.database_oid
            && ps.generic_plan.as_ref().is_none_or(|g| g.role.is_none_or(|r| r == env.current_user()));
        current.then_some(guc_snap.plan_cache_mode())
    }

    pub(crate) fn open_portal_with_guc(
        &mut self,
        portal_name: &str,
        stmt_name: &str,
        params: ParamValues,
        result_formats: Vec<FormatCode>,
        cached_guc: Option<&crate::session::PlanCacheGucSnapshot>,
    ) -> Result<()> {
        // PG creates the portal (duplicate check) before looking the statement up.
        if !portal_name.is_empty() && self.name_taken(portal_name) {
            return Err(PgError::new(SqlState(*b"42P03"), format!("cursor \"{portal_name}\" already exists")));
        }
        // Fast path: when already current (e.g. immediately after `bind_message` checked/revalidated),
        // avoid a second `ensure_current()` + `refresh_env()` + full `PreparedStatement` clone.
        let (is_current_mode, meta) = {
            let mode = self.portal_stmt_current_mode(stmt_name, cached_guc);
            let ps = self
                .prepared
                .get(stmt_name)
                .ok_or_else(|| crate::prepared::missing_statement(stmt_name))?;
            let meta = mode.map(|m| {
                let is_cursor_read = matches!(
                    ps.cursor.as_deref(),
                    Some(SimpleStatement::Read { moving: false, .. })
                );
                let has_query_generic = ps.generic_plan.is_some()
                    && ps.bound.as_ref().is_some_and(BoundStatement::starts_query);
                let uses_generic = ps.uses_generic(m);
                (
                    is_cursor_read,
                    ps.param_types.len(),
                    ps.columns.as_ref().map(Vec::len),
                    has_query_generic,
                    uses_generic,
                )
            });
            (mode, meta)
        };
        if let (Some(_), Some((is_cursor_read, param_len, col_len, has_query_generic, uses_generic))) =
            (is_current_mode, meta)
        {
            if params.values.len() != param_len {
                return Err(PgError::new(
                    SqlState::PROTOCOL_VIOLATION,
                    format!(
                        "bind message supplies {} parameters, but prepared statement \"{}\" requires {}",
                        params.values.len(),
                        stmt_name,
                        param_len
                    ),
                ));
            }
            if !is_cursor_read && has_query_generic && uses_generic {
                if let Some(ncols) = col_len {
                    column_formats(ncols, &result_formats)?;
                }
                let (text, cursor, statement, views, plan, columns, raw, from_sql, query_id) = {
                    let ps = self
                        .prepared
                        .get_mut(stmt_name)
                        .ok_or_else(|| crate::prepared::missing_statement(stmt_name))?;
                    ps.generic_plans += 1;
                    let plan = ps.generic_plan.as_ref().map(|g| Rc::clone(&g.plan));
                    (
                        ps.text.clone(),
                        ps.cursor.clone(),
                        ps.bound.clone(),
                        ps.views.clone(),
                        plan,
                        ps.columns.clone(),
                        ps.raw.clone(),
                        ps.from_sql,
                        ps.query_id,
                    )
                };
                let bound_with = self.env.as_ref().map(|env| env.snapshot().clone());
                let portal = Portal {
                    name: portal_name.to_string(),
                    stmt_name: stmt_name.to_string(),
                    text,
                    cursor,
                    statement,
                    views,
                    plan,
                    params,
                    result_formats,
                    columns,
                    state: PortalState::Ready,
                    depth: self.portals.depth(),
                    raw,
                    from_sql,
                    bound_with,
                    query_id,
                };
                self.portals.insert(portal);
                return Ok(());
            }
        }
        // Revalidate against catalog changes (Bind plans against the current catalog).
        let ps = self.ensure_current(stmt_name)?;
        if params.values.len() != ps.param_types.len() {
            return Err(PgError::new(
                SqlState::PROTOCOL_VIOLATION,
                format!(
                    "bind message supplies {} parameters, but prepared statement \"{}\" requires {}",
                    params.values.len(),
                    stmt_name,
                    ps.param_types.len()
                ),
            ));
        }
        // FETCH describes the cursor that exists now, not the one that existed at Parse.
        let columns = match ps.cursor.as_deref() {
            Some(SimpleStatement::Read { name, moving: false, .. }) => self.cursor_columns(name)?,
            _ => ps.columns.clone(),
        };
        // A statement that returns no rows ignores the result formats (PG `PortalSetResultFormat`).
        if let Some(columns) = columns.as_ref() {
            column_formats(columns.len(), &result_formats)?;
        }
        let plan = self.plan_for(&ps, &params.values)?;
        let bound_with = self.env.as_ref().map(|env| env.snapshot().clone());
        let query_id = ps.query_id;
        let portal = Portal {
            name: portal_name.to_string(),
            stmt_name: stmt_name.to_string(),
            text: ps.text.clone(),
            cursor: ps.cursor.clone(),
            statement: ps.bound.clone(),
            views: ps.views.clone(),
            plan,
            params,
            result_formats,
            columns,
            state: PortalState::Ready,
            depth: self.portals.depth(),
            raw: ps.raw,
            from_sql: ps.from_sql,
            bound_with,
            query_id,
        };
        self.portals.insert(portal);
        Ok(())
    }

    /// Run/continue a portal for up to `max_rows` rows (0 = unlimited) and encode the rows with the
    /// portal's result formats. Also executes portals created by SQL `DECLARE`.
    pub(crate) fn run_portal(&mut self, portal_name: &str, max_rows: u32) -> Result<PortalOutput> {
        let mut portal = match self.portals.remove(portal_name) {
            Some(p) => p,
            None => {
                if self.has_declared_cursor(portal_name) {
                    return self.run_declared_portal(portal_name, max_rows);
                }
                return Err(PgError::new(
                    SqlState::INVALID_CURSOR_NAME,
                    format!("portal \"{portal_name}\" does not exist"),
                ));
            }
        };
        let result = self.advance_with_state(&mut portal, max_rows);
        // Portals die with the transaction: keep it only while one is open.
        if self.txn.is_some() {
            self.portals.insert(portal);
        }
        result
    }

    /// Wire encoding of one value (module docs).
    pub fn encode_value(&self, ty: TypeId, value: &Datum, format: FormatCode) -> Result<Option<Vec<u8>>> {
        if value.is_null() {
            return Ok(None);
        }
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let ctx = self.io_ctx(&cfg);
        encode_datum(&ctx, ty, value, format)
    }

    /// Text output of a non-NULL `value`, with the OIDs of the relations and of the types that
    /// its `reg*` output names, at any depth: `(text, relations, types)`.
    pub fn encode_text_naming(&self, ty: TypeId, value: &Datum) -> Result<EncodedTextNaming> {
        let seen = pgarbor_catalog::env::RegSeen::default();
        let env = self.env.clone().map(|env| env.with_reg_seen(seen.clone()));
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let mut ctx = self.io_ctx(&cfg);
        if let Some(env) = env.as_ref() {
            ctx.env = env;
        }
        let text = if value.is_null() { None } else { encode_datum(&ctx, ty, value, FormatCode::Text)? };
        let (mut relations, mut types) = (Vec::new(), Vec::new());
        for &(kind, oid) in seen.lock().map_err(|_| PgError::internal("reg* recorder poisoned"))?.iter() {
            match kind {
                RegKind::Class => relations.push(oid),
                RegKind::Type => types.push(oid),
                _ => {}
            }
        }
        Ok((text, relations, types))
    }

    /// Encode a whole row (module docs).
    pub fn encode_row(&self, columns: &[ColumnInfo], formats: &[FormatCode], row: &[Datum]) -> Result<EncodedRow> {
        let per_column = column_formats(columns.len(), formats)?;
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let ctx = self.io_ctx(&cfg);
        encode_row_with(&ctx, columns, &per_column, row)
    }

    /// Decode one Bind parameter (module docs). `None` bytes = SQL NULL.
    pub fn decode_param(&self, ty: TypeId, bytes: Option<&[u8]>, format: FormatCode) -> Result<Datum> {
        if bytes.is_none() {
            return Ok(Datum::Null);
        }
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let ctx = self.io_ctx(&cfg);
        decode_with(&ctx, ty, bytes, format)
    }

    /// Apply the domain constraints of `ty` to the value of a bound parameter, NULL included. PG does
    /// this in the type's input or receive function (`domain_in`, `domain_recv`).
    pub(crate) fn check_param_domains(&mut self, ty: TypeId, value: &Datum) -> Result<()> {
        if !pgarbor_exec::eval_cast::holds_domain(self.type_env(), ty.oid) {
            return Ok(());
        }
        let env = self.refresh_env()?;
        let check = |cx: &mut pgarbor_exec::context::ExecContext| {
            pgarbor_exec::eval_cast::check_param_domains(cx, ty, value)
        };
        self.with_exec("BIND", &env, Vec::new(), Vec::new(), check).map(|_| ())
    }
}
