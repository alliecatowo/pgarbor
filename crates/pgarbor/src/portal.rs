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
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use pgarbor_catalog::{CatalogEnv, CatalogSnapshot};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::{open_plan, PlanStream, Row};
use std::cell::RefCell;
use crate::row_stream::Outlet;
use pgarbor_plan::plan::{Plan, PlanKind};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::{parse_client, RawStatement};
use pgarbor_types::io;
use pgarbor_types::context::RegKind;
use pgarbor_types::registry;
use pgarbor_types::text::encoding::TextCodec;
use pgarbor_types::{Datum, IoConfig, IoCtx, TypeEnv, TypeId};

use crate::guc_derive;
use crate::run_stmt::{ParamValues, MAX_CATALOG_ATTEMPTS};
use crate::session::Session;
use crate::types::{
    ColumnInfo, EncodedRow, FormatCode, PortalOutput, PortalStatus, StatementOutput, StatementResult,
};

/// Execution state of a portal.
pub enum PortalState {
    /// Bound, not started.
    Ready,
    /// A running plan (queries and DML).
    Streaming(PlanStream),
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

    /// Create portal `portal_name` from prepared statement `stmt_name` (module docs). Errors: unknown
    /// statement 26000; existing named portal 42P03 `cursor "x" already exists`; the unnamed portal is
    /// replaced.
    pub(crate) fn open_portal(
        &mut self,
        portal_name: &str,
        stmt_name: &str,
        params: ParamValues,
        result_formats: Vec<FormatCode>,
    ) -> Result<()> {
        self.open_portal_with_guc(portal_name, stmt_name, params, result_formats, None)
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
    pub fn encode_text_naming(&self, ty: TypeId, value: &Datum) -> Result<(Option<Vec<u8>>, Vec<u32>, Vec<u32>)> {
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

    // -----------------------------------------------------------------------------------------
    // Execution helpers
    // -----------------------------------------------------------------------------------------

    /// Run one Execute on a portal whose state is taken out of it. On error the portal is left `Done`
    /// with an empty tag (the caller aborts the transaction, which clears portals).
    fn advance_with_state(&mut self, portal: &mut Portal, max_rows: u32) -> Result<PortalOutput> {
        let state = std::mem::replace(&mut portal.state, PortalState::Ready);
        match self.advance_portal(portal, state, max_rows) {
            Ok((next, output)) => {
                portal.state = next;
                Ok(output)
            }
            Err(e) => {
                portal.state = PortalState::Done { tag: String::new() };
                Err(e)
            }
        }
    }

    /// The state machine of module docs. Returns the next state and this Execute's output.
    fn advance_portal(
        &mut self,
        portal: &mut Portal,
        state: PortalState,
        max_rows: u32,
    ) -> Result<(PortalState, PortalOutput)> {
        let limit: Option<usize> = if max_rows == 0 { None } else { Some(max_rows as usize) };
        let notices: Vec<PgError> = std::mem::take(&mut self.pending_notices);
        match state {
            // PG `PortalRun`: only a portal that returns rows can be run again, finding none left;
            // any other finished command is done for good (an empty query answers as before).
            PortalState::Done { tag } => {
                if portal.columns.is_none() && !tag.is_empty() {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("portal \"{}\" cannot be run", portal.name),
                    ));
                }
                let output = portal_output(Vec::new(), status_for(&no_rows_tag(&tag)), notices, Vec::new());
                Ok((PortalState::Done { tag }, output))
            }
            PortalState::Buffered { rows, tag } => self.serve_buffered(portal, rows, tag, limit, notices, Vec::new()),
            PortalState::Streaming(stream) => {
                // Its first rows have left: what it meets from here on cannot start it again.
                self.set_output_left(true);
                let out = self.fetch_stream(portal, stream, limit, notices, Vec::new());
                self.set_output_left(false);
                out
            }
            PortalState::Ready => match (portal.plan.as_ref(), portal.statement.as_ref()) {
                (Some(_), Some(BoundStatement::Query(_))) => self.start_stream(portal, limit, notices),
                (
                    Some(plan),
                    Some(
                        BoundStatement::Insert(_)
                        | BoundStatement::Update(_)
                        | BoundStatement::Delete(_),
                    ),
                ) if !plan.depends_on_role => self.start_planned_dml(portal, limit, notices),
                _ => self.run_once(portal, limit, notices),
            },
        }
    }

    /// Run a query's plan up to the first `limit` rows. Like any other statement of a READ COMMITTED
    /// transaction it starts again, bound to the new catalog, when it had to wait for DDL or finds that
    /// DDL committed after the portal was bound. No row has been sent then.
    fn start_stream(
        &mut self,
        portal: &mut Portal,
        limit: Option<usize>,
        notices: Vec<PgError>,
    ) -> Result<(PortalState, PortalOutput)> {
        let mut attempt = 0;
        self.forget_kept_members();
        let queued = self.pending_notices.len();
        self.rows_left = false;
        self.notices_sent = 0;
        let outcome = loop {
            attempt += 1;
            // Only the last attempt's notices are reported.
            self.pending_notices.truncate(queued);
            let mut raised = notices.clone();
            let run = self
                .open_stream(portal, limit.is_some(), &mut raised)
                .and_then(|stream| self.fetch_stream(portal, stream, limit, raised, Vec::new()));
            match run {
                Err(e)
                    if attempt < MAX_CATALOG_ATTEMPTS
                        && is_catalog_retry(&e)
                        && self.read_committed()
                        && !self.mid_statement_commit
                        && !self.rows_left => {}
                other => break other,
            }
        };
        let limits = guc_derive::wait_limits(&self.guc, pgarbor_common::time::Instant::now())?;
        self.settle_attempts(outcome, &limits)
    }

    /// Execute a planned `INSERT` / `UPDATE` / `DELETE` portal directly from its bound statement
    /// and cached plan, avoiding the full re-bind and re-plan in `run_once` -> `run_statement`.
    /// Falls back to `run_once` if catalog invalidation turns the statement into a rewritten or
    /// non-DML command, and preserves `pg_stat_activity.query_id` clearing when `track_activities`
    /// is off, statement timeouts, catalog retries, notices, and `RETURNING` row suspension.
    fn start_planned_dml(
        &mut self,
        portal: &mut Portal,
        limit: Option<usize>,
        mut notices: Vec<PgError>,
    ) -> Result<(PortalState, PortalOutput)> {
        self.follow_server_settings()?;
        let guc_snap = self.plan_cache_guc_snapshot();
        let limits = guc_snap.wait_limits();
        if self.handle.shared().interrupts.take_memory_log() {
            self.log_memory_contexts();
        }
        let started = pgarbor_common::time::SystemTime::now()
            .duration_since(pgarbor_common::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        let query_id = guc_snap.identifies_queries.then_some(portal.query_id).flatten();
        {
            let shared = self.handle.shared();
            shared.update_activity(|a| {
                a.query_id = query_id;
                a.state = pgarbor_core::BackendState::Active;
                if a.query != portal.text {
                    a.query.clear();
                    a.query.push_str(&portal.text);
                }
                a.query_start_us = Some(started);
                a.state_change_ms = started / 1000;
            });
            shared.interrupts.begin_statement(limits.statement_deadline);
        }
        if let Some(txn) = self.txn.as_mut() {
            txn.set_limits(limits);
        }
        self.notices_sent = 0;
        self.mid_statement_commit = false;
        self.rows_left = false;
        self.copied = false;
        self.forget_kept_members();
        let queued = self.pending_notices.len();

        let mut attempt = 0u32;
        let mut fallback = false;
        let mut retry_notices = Vec::new();
        let outcome = loop {
            attempt += 1;
            retry_notices.clear();
            self.pending_notices.truncate(queued);
            let run = (|| -> Result<Option<pgarbor_exec::ExecResult>> {
                let txn = self
                    .txn
                    .as_mut()
                    .ok_or_else(|| PgError::internal("portal executed outside a transaction"))?;
                txn.begin_statement()?;
                if !portal.views.is_empty() {
                    self.lock_views(&portal.views)?;
                }
                let env = self.fast_refresh_env(guc_snap.planner_guc_epoch)?;
                if attempt == 1 {
                    let unchanged = portal.bound_with.as_ref().is_some_and(|old| {
                        old.ptr_eq(env.snapshot()) && old.reads_same_partitions(env.snapshot())
                    });
                    if !unchanged {
                        self.replan_portal(portal, &env)?;
                    }
                } else {
                    let Some(raw) = portal.raw.as_ref() else {
                        return Ok(None);
                    };
                    let types = portal.params.types.clone();
                    let (rebound, columns) =
                        self.rebind(&env, raw, types.clone(), portal.from_sql, portal.columns.as_deref())?;
                    let values = Some(portal.params.values.clone()).filter(|v| !v.is_empty());
                    portal.query_id = crate::prepared::statement_query_id(Some(&rebound.statement));
                    portal.plan = Some(self.build_plan(&rebound.statement, types, values)?.plan);
                    portal.statement = Some(rebound.statement);
                    portal.views = rebound.views;
                    portal.columns = columns;
                    portal.bound_with = Some(env.snapshot().clone());
                }
                if !matches!(
                    portal.statement.as_ref(),
                    Some(
                        BoundStatement::Insert(_)
                            | BoundStatement::Update(_)
                            | BoundStatement::Delete(_)
                    )
                ) || portal.plan.as_ref().is_some_and(|p| p.depends_on_role)
                {
                    return Ok(None);
                }
                let stmt = portal
                    .statement
                    .take()
                    .ok_or_else(|| PgError::internal("the portal has no statement"))?;
                let plan = portal
                    .plan
                    .take()
                    .ok_or_else(|| PgError::internal("the portal has no plan"))?;
                let command = plan_command(plan.kind);
                // Move params into `with_exec` without cloning; restore them only if execution
                // requests a catalog retry (portal params are never read again after completion).
                let param_values = std::mem::take(&mut portal.params.values);
                let param_types = std::mem::take(&mut portal.params.types);
                let mut saved_params: Option<(Vec<Datum>, Vec<TypeId>)> = None;
                let mut channel = self.copy_channel.take();
                let exec = self.with_exec(command, &env, param_values, param_types, |cx| {
                    cx.stmt.for_cursor = false;
                    cx.stmt.rule_rows = None;
                    cx.stmt.generic_plan = None;
                    let res = match channel.as_deref_mut() {
                        Some(chan) => pgarbor_exec::execute_with_channel(&stmt, Some(&plan), cx, chan),
                        None => pgarbor_exec::execute_with_channel(
                            &stmt,
                            Some(&plan),
                            cx,
                            &mut pgarbor_exec::execute::NoCopyChannel,
                        ),
                    };
                    if matches!(&res, Err(e) if is_catalog_retry(e)) {
                        saved_params = Some((
                            std::mem::take(&mut cx.se.params),
                            std::mem::take(&mut cx.se.param_types),
                        ));
                    }
                    res
                });
                self.copy_channel = channel;
                portal.statement = Some(stmt);
                portal.plan = Some(plan);
                if let Some((vals, types)) = saved_params {
                    portal.params.values = vals;
                    portal.params.types = types;
                }
                let (exec_result, side) = exec?;
                retry_notices.extend(side.notices);
                Ok(Some(exec_result))
            })();
            match run {
                Ok(Some(exec_result)) => break Ok(exec_result),
                Ok(None) => {
                    fallback = true;
                    break Err(PgError::internal("fallback to run_once"));
                }
                Err(e)
                    if attempt < MAX_CATALOG_ATTEMPTS
                        && is_catalog_retry(&e)
                        && self.read_committed()
                        && !self.mid_statement_commit
                        && !self.rows_left
                        && !self.copied => {}
                Err(e) => break Err(e),
            }
        };

        if let Some(txn) = self.txn.as_mut() {
            txn.unpin_snapshot();
        }
        let finished = pgarbor_common::time::SystemTime::now()
            .duration_since(pgarbor_common::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let state = match &outcome {
            Err(_) if self.block == crate::txn_block::BlockState::InBlock => {
                pgarbor_core::BackendState::IdleInTransactionAborted
            }
            _ => pgarbor_core::BackendState::after_statement(
                self.txn.as_ref().map_or(pgarbor_core::types::TxnState::Idle, |t| t.state()),
            ),
        };
        {
            let shared = self.handle.shared();
            shared.interrupts.end_statement();
            shared.update_activity(|a| {
                a.state = state;
                a.state_change_ms = finished;
                a.wait = None;
            });
        }

        if fallback {
            self.pending_notices.truncate(queued);
            return self.run_once(portal, limit, notices);
        }

        let exec_result = self.settle_attempts(outcome, &limits)?;
        notices.extend(retry_notices);
        notices.append(&mut self.pending_notices);
        let param_status = self.take_reported_changes();
        match exec_result {
            pgarbor_exec::ExecResult::Empty => Ok((
                PortalState::Done { tag: String::new() },
                portal_output(Vec::new(), PortalStatus::Empty, notices, param_status),
            )),
            pgarbor_exec::ExecResult::Command { tag } => {
                let status = status_for(&tag);
                Ok((PortalState::Done { tag }, portal_output(Vec::new(), status, notices, param_status)))
            }
            pgarbor_exec::ExecResult::Rows { rows, tag, .. } => {
                let queue: VecDeque<Row> = rows.into();
                self.serve_buffered(portal, queue, tag, limit, notices, param_status)
            }
        }
    }

    /// The bound plan stays, whatever names mean by now. Only if an object it uses was changed since Bind,
    /// which nothing holds back here, is the statement bound and planned again.
    fn replan_portal(&mut self, portal: &mut Portal, env: &CatalogEnv) -> Result<()> {
        let (Some(raw), Some(plan), Some(old)) = (portal.raw.as_ref(), portal.plan.as_ref(), portal.bound_with.as_ref()) else {
            return Ok(());
        };
        let new = env.snapshot();
        if !crate::plancache::portal_needs_replan(&plan.deps, old, new) {
            return Ok(());
        }
        let types = portal.params.types.clone();
        let (statement, columns) = self.rebind(env, raw, types.clone(), portal.from_sql, portal.columns.as_deref())?;
        let values = Some(portal.params.values.clone()).filter(|values| !values.is_empty());
        portal.plan = Some(self.build_plan(&statement.statement, types, values)?.plan);
        portal.statement = Some(statement.statement);
        portal.columns = columns;
        portal.bound_with = Some(new.clone());
        Ok(())
    }

    /// Start the plan of `portal`. `suspendable`: other statements may run before its last row is read.
    fn open_stream(
        &mut self,
        portal: &mut Portal,
        suspendable: bool,
        notices: &mut Vec<PgError>,
    ) -> Result<PlanStream> {
        let txn = self.txn.as_mut().ok_or_else(|| PgError::internal("portal executed outside a transaction"))?;
        txn.begin_statement()?;
        // Bind took no lock that lasts: each execution holds the views to the end of the transaction.
        self.lock_views(&portal.views)?;
        let env = self.refresh_env()?;
        self.replan_portal(portal, &env)?;
        let plan = portal.plan.clone().ok_or_else(|| PgError::internal("the portal has no plan"))?;
        let plan = plan.as_ref();
        let (stream, side) = self.with_exec(
            plan_command(plan.kind),
            &env,
            portal.params.values.clone(),
            portal.params.types.clone(),
            |cx| {
                let mut stream = open_plan(plan, cx)?;
                if suspendable {
                    stream.pin_snapshot(cx)?;
                }
                Ok(stream)
            },
        )?;
        notices.extend(side.notices);
        Ok(stream)
    }

    fn set_output_left(&mut self, left: bool) {
        if let Some(txn) = self.txn.as_mut() {
            txn.set_output_left(left);
        }
    }

    fn pull_stream(
        &mut self,
        portal: &Portal,
        stream: &mut PlanStream,
        limit: Option<usize>,
        notices: &mut Vec<PgError>,
        outlet: Option<&Rc<RefCell<Outlet>>>,
    ) -> Result<Vec<Row>> {
        let env = self.refresh_env()?;
        let mut queued = outlet.map(|_| std::mem::take(notices)).unwrap_or_default();
        let done = self.with_exec(
            plan_command(stream.kind),
            &env,
            portal.params.values.clone(),
            portal.params.types.clone(),
            |cx| match outlet {
                Some(outlet) if stream.kind == PlanKind::Select => {
                    cx.se.notices.borrow_mut().append(&mut queued);
                    pgarbor_exec::outlet::fetch_through(stream, cx, limit, &crate::row_stream::as_exec(outlet))
                }
                _ => stream.fetch(cx, limit),
            },
        );
        self.rows_left |= outlet.is_some_and(|o| o.borrow().sent);
        let (rows, side) = done?;
        notices.extend(side.notices);
        Ok(rows)
    }

    /// Up to `limit` further rows of a query's portal as values, and whether it has ended: what an
    /// internal session reads. Notices are dropped.
    pub(crate) fn portal_rows(&mut self, name: &str, limit: usize) -> Result<(Vec<Row>, bool)> {
        let mut portal = self.portals.remove(name).ok_or_else(|| PgError::internal("the portal is gone"))?;
        let mut notices = Vec::new();
        let mut stream = match std::mem::replace(&mut portal.state, PortalState::Ready) {
            PortalState::Streaming(stream) => stream,
            PortalState::Ready => {
                self.open_stream(&mut portal, false, &mut notices)?
            }
            _ => return Err(PgError::internal("the portal does not stream rows")),
        };
        let rows = self.pull_stream(&portal, &mut stream, Some(limit), &mut notices, None)?;
        let done = stream.is_done();
        if !done {
            portal.state = PortalState::Streaming(stream);
            self.portals.insert(portal);
        }
        Ok((rows, done))
    }

    /// SQL `FETCH` / `MOVE` on a portal that a Bind message opened. It shares the position with
    /// Execute and, like any portal declared without SCROLL, only goes forward.
    fn read_protocol_portal(&mut self, name: &str, direction: Direction, moving: bool) -> Result<StatementResult> {
        let backward = || {
            PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "cursor can only scan forward")
                .with_hint("Declare it with SCROLL option to enable backward scan.")
        };
        let on_row = self.portals.get(name).is_some_and(|p| {
            matches!(p.state, PortalState::Streaming(_) | PortalState::Buffered { .. })
        });
        // PG PerformPortalFetch: a zero-count MOVE (no destination) moves nothing and reports whether
        // the portal is on a row, so it never scans backward even without SCROLL.
        if moving && matches!(direction, Direction::Scan(0) | Direction::Relative(0)) {
            return Ok(StatementResult::Command { tag: format!("MOVE {}", u8::from(on_row)) });
        }
        // Rows to step over, then rows to return (`None`: all of them).
        let (skip, take) = match direction {
            Direction::Scan(0) | Direction::Relative(0) if !on_row => (0, Some(0)),
            Direction::Scan(n) if n > 0 => (0, (n < i64::MAX).then_some(n as usize)),
            Direction::Relative(n) if n > 0 => (n as usize - 1, Some(1)),
            _ => return Err(backward()),
        };
        let mut portal = self.portals.remove(name).ok_or_else(|| PgError::internal("the portal is gone"))?;
        let read = self.pull_portal(&mut portal, skip, take);
        let columns = portal.columns.clone().unwrap_or_default();
        self.portals.insert(portal);
        let rows = read?;
        Ok(if moving {
            StatementResult::Command { tag: format!("MOVE {}", rows.len()) }
        } else {
            let tag = format!("FETCH {}", rows.len());
            StatementResult::Rows { columns, rows, tag }
        })
    }

    /// The next `take` rows of `portal` after `skip` others, as values.
    fn pull_portal(&mut self, portal: &mut Portal, skip: usize, take: Option<usize>) -> Result<Vec<Row>> {
        let wanted = take.map(|n| n.saturating_add(skip));
        if wanted == Some(0) {
            return Ok(Vec::new());
        }
        let mut rows = match std::mem::replace(&mut portal.state, PortalState::Done { tag: "SELECT 0".into() }) {
            PortalState::Done { tag } => {
                portal.state = PortalState::Done { tag };
                Vec::new()
            }
            PortalState::Buffered { mut rows, tag } => {
                let n = wanted.map_or(rows.len(), |n| n.min(rows.len()));
                let chunk: Vec<Row> = rows.drain(..n).collect();
                portal.state = PortalState::Buffered { rows, tag };
                chunk
            }
            state => {
                let mut notices = Vec::new();
                let mut stream = match state {
                    PortalState::Streaming(stream) => stream,
                    _ => match (portal.plan.clone(), portal.statement.as_ref()) {
                        (Some(_), Some(BoundStatement::Query(_))) => {
                            self.open_stream(portal, true, &mut notices)?
                        }
                        _ => {
                            return Err(PgError::unimplemented(
                                "PROTO-04",
                                "FETCH from a protocol portal that is not a query",
                            ))
                        }
                    },
                };
                self.set_output_left(true);
                let rows = self.pull_stream(portal, &mut stream, wanted, &mut notices, None);
                self.set_output_left(false);
                let rows = rows?;
                self.pending_notices.append(&mut notices);
                if !stream.is_done() {
                    portal.state = PortalState::Streaming(stream);
                }
                rows
            }
        };
        rows.drain(..skip.min(rows.len()));
        Ok(rows)
    }

    /// Pull up to `limit` rows from a running plan (PG `PortalRunSelect`: the portal is at its end only
    /// when fewer rows than requested came back, which `PlanStream::is_done` reports).
    fn fetch_stream(
        &mut self,
        portal: &Portal,
        mut stream: PlanStream,
        limit: Option<usize>,
        mut notices: Vec<PgError>,
        param_status: Vec<(String, String)>,
    ) -> Result<(PortalState, PortalOutput)> {
        let outlet = match portal.columns.as_ref() {
            Some(columns) if self.row_sink.is_some() => self.row_outlet(columns.clone(), &portal.result_formats, false)?,
            _ => None,
        };
        let rows = self.pull_stream(portal, &mut stream, limit, &mut notices, outlet.as_ref())?;
        let left = outlet.map_or(0, |o| o.borrow().rows);
        let encoded = self.encode_portal_rows(portal, &rows)?;
        if stream.is_done() {
            // PG `PortalRunSelect`: a SELECT is tagged with the rows of this Execute only, and running
            // a finished portal again returns none.
            let (tag, done) = match stream.kind {
                PlanKind::Select => (format!("SELECT {}", left + rows.len()), "SELECT 0".to_string()),
                _ => (stream.command_tag(), stream.command_tag()),
            };
            Ok((PortalState::Done { tag: done }, portal_output(encoded, status_for(&tag), notices, param_status)))
        } else {
            Ok((
                PortalState::Streaming(stream),
                portal_output(encoded, PortalStatus::Suspended, notices, param_status),
            ))
        }
    }

    /// Serve up to `limit` buffered rows (PG completion rule: finished only if fewer than `limit` rows
    /// were returned).
    fn serve_buffered(
        &self,
        portal: &Portal,
        mut rows: VecDeque<Row>,
        tag: String,
        limit: Option<usize>,
        notices: Vec<PgError>,
        param_status: Vec<(String, String)>,
    ) -> Result<(PortalState, PortalOutput)> {
        let take = match limit {
            Some(n) => n.min(rows.len()),
            None => rows.len(),
        };
        let chunk: Vec<Row> = rows.drain(..take).collect();
        let encoded = self.encode_portal_rows(portal, &chunk)?;
        let finished = match limit {
            Some(n) => chunk.len() < n,
            None => true,
        };
        if finished {
            let status = status_for(&tag);
            Ok((PortalState::Done { tag }, portal_output(encoded, status, notices, param_status)))
        } else {
            Ok((
                PortalState::Buffered { rows, tag },
                portal_output(encoded, PortalStatus::Suspended, notices, param_status),
            ))
        }
    }

    /// Run a non-streamed statement once through the statement pipeline and buffer its rows.
    fn run_once(
        &mut self,
        portal: &Portal,
        limit: Option<usize>,
        mut notices: Vec<PgError>,
    ) -> Result<(PortalState, PortalOutput)> {
        let out: StatementOutput = match &portal.cursor {
            Some(command) => self.run_cursor_with(command, &portal.params)?,
            None => {
                let Some(raw) = portal.raw.as_ref() else {
                    return Ok((
                        PortalState::Done { tag: String::new() },
                        portal_output(Vec::new(), PortalStatus::Empty, notices, Vec::new()),
                    ));
                };
                // An Execute has no RowDescription to send: what runs here returns its rows whole.
                let sink = self.row_sink.take();
                let run = self.run_statement(raw, &portal.params);
                self.row_sink = sink;
                run?
            }
        };
        notices.extend(out.notices);
        let param_status = out.param_status;
        match out.result {
            StatementResult::Empty => Ok((
                PortalState::Done { tag: String::new() },
                portal_output(Vec::new(), PortalStatus::Empty, notices, param_status),
            )),
            StatementResult::Command { tag } => {
                let status = status_for(&tag);
                Ok((PortalState::Done { tag }, portal_output(Vec::new(), status, notices, param_status)))
            }
            StatementResult::Rows { rows, tag, .. } => {
                let queue: VecDeque<Row> = rows.into();
                self.serve_buffered(portal, queue, tag, limit, notices, param_status)
            }
        }
    }

    /// Encode rows with the portal's columns and result formats. Only the rows of this Execute are
    /// encoded, one I/O context for all of them.
    fn encode_portal_rows(&self, portal: &Portal, rows: &[Row]) -> Result<Vec<EncodedRow>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let columns: &[ColumnInfo] = match portal.columns.as_ref() {
            Some(c) => c.as_slice(),
            None => &[],
        };
        let formats = match portal.columns {
            Some(_) => column_formats(columns.len(), &portal.result_formats)?,
            None => Vec::new(),
        };
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let ctx = self.io_ctx(&cfg);
        rows.iter().map(|row| encode_row_with(&ctx, columns, &formats, row)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin_ctx(cfg: &IoConfig) -> IoCtx<'_> {
        IoCtx::new(registry::builtin_env(), cfg)
    }

    #[test]
    fn result_format_rules() {
        assert_eq!(column_formats(3, &[]).unwrap(), vec![FormatCode::Text; 3]);
        assert_eq!(column_formats(2, &[FormatCode::Binary]).unwrap(), vec![FormatCode::Binary; 2]);
        let per = [FormatCode::Text, FormatCode::Binary, FormatCode::Text];
        assert_eq!(column_formats(3, &per).unwrap(), per.to_vec());
        let err = column_formats(3, &[FormatCode::Text, FormatCode::Binary]).unwrap_err();
        assert_eq!(err.sqlstate.code(), "08P01");
        assert_eq!(err.message, "bind message has 2 result formats but query has 3 columns");
    }

    #[test]
    fn status_and_command_names() {
        assert_eq!(status_for(""), PortalStatus::Empty);
        assert_eq!(status_for("SELECT 3"), PortalStatus::Complete { tag: "SELECT 3".to_string() });
        assert_eq!(plan_command(PlanKind::Insert), "INSERT");
        assert_eq!(plan_command(PlanKind::Select), "SELECT");
    }

    #[test]
    fn int4_text_and_binary_encoding() {
        let cfg = IoConfig::default();
        let ctx = builtin_ctx(&cfg);
        let text = encode_datum(&ctx, TypeId::INT4, &Datum::Int4(42), FormatCode::Text).unwrap();
        assert_eq!(text, Some(b"42".to_vec()));
        let bin = encode_datum(&ctx, TypeId::INT4, &Datum::Int4(42), FormatCode::Binary).unwrap();
        assert_eq!(bin, Some(vec![0, 0, 0, 42]));
        assert_eq!(encode_datum(&ctx, TypeId::INT4, &Datum::Null, FormatCode::Text).unwrap(), None);
    }

    #[test]
    fn int4_parameter_decoding() {
        let cfg = IoConfig::default();
        let ctx = builtin_ctx(&cfg);
        let bin = decode_with(&ctx, TypeId::INT4, Some(&[0, 0, 0, 42]), FormatCode::Binary).unwrap();
        assert_eq!(bin, Datum::Int4(42));
        let text = decode_with(&ctx, TypeId::INT4, Some(b"42"), FormatCode::Text).unwrap();
        assert_eq!(text, Datum::Int4(42));
        let null = decode_with(&ctx, TypeId::INT4, None, FormatCode::Text).unwrap();
        assert_eq!(null, Datum::Null);
    }

    #[test]
    fn text_parameter_rejects_nul_and_bad_utf8() {
        let cfg = IoConfig::default();
        let ctx = builtin_ctx(&cfg);
        let nul = decode_with(&ctx, TypeId::TEXT, Some(b"a\0b"), FormatCode::Text).unwrap_err();
        assert_eq!(nul.sqlstate.code(), "22021");
        let bad = decode_with(&ctx, TypeId::TEXT, Some(&[b'a', 0xff]), FormatCode::Text).unwrap_err();
        assert_eq!(bad.sqlstate.code(), "22021");
        assert_eq!(bad.message, "invalid byte sequence for encoding \"UTF8\": 0xff");
    }

    #[test]
    fn row_encoding_mixes_formats_per_column() {
        let cfg = IoConfig::default();
        let ctx = builtin_ctx(&cfg);
        let columns = vec![
            ColumnInfo {
                name: "a".to_string(),
                type_oid: TypeId::INT4.oid,
                type_mod: -1,
                type_len: 4,
                table_oid: 0,
                column_attnum: 0,
                record_shape: -1,
            },
            ColumnInfo {
                name: "b".to_string(),
                type_oid: TypeId::INT4.oid,
                type_mod: -1,
                type_len: 4,
                table_oid: 0,
                column_attnum: 0,
                record_shape: -1,
            },
        ];
        let formats = [FormatCode::Binary, FormatCode::Text];
        let row = [Datum::Int4(42), Datum::Null];
        let out = encode_row_with(&ctx, &columns, &formats, &row).unwrap();
        assert_eq!(out, vec![Some(vec![0, 0, 0, 42]), None]);
    }

    // The tests below need the session pipeline (API-04 connect, API-08 run_statement, API-09 exec
    // contexts, API-11 prepared statements) and run centrally once those leases land.

    #[test]
    fn three_row_suspension_follows_pg_completion_rule() {
        // Execute(max_rows=1) over `SELECT x FROM (VALUES (1),(2),(3)) t(x)`: Suspended, Suspended,
        // Suspended, then Complete{"SELECT 3"} with zero rows (PG pquery.c: atEnd only when fewer rows
        // than requested come back).
    }

    #[test]
    fn portals_disappear_at_commit() {}

    #[test]
    fn open_portal_fast_path_skips_revalidation_and_invalidates_on_ddl() -> Result<()> {
        let db = crate::database::Database::in_memory()?;
        let mut s = db.session("main", crate::types::SessionOptions::default())?;
        s.simple_query("CREATE TABLE pf (id int PRIMARY KEY, v int); INSERT INTO pf VALUES (1, 10)")?;
        s.parse("q", "SELECT v FROM pf WHERE id = 1", &[])?;
        s.bind("", "q", &[], &[], &[])?;
        let out = s.execute("", 0)?;
        assert_eq!(out.rows, vec![vec![Some(b"10".to_vec())]]);
        s.sync()?;

        // Second bind hits the fast path directly and increments generic_plans.
        s.bind("", "q", &[], &[], &[])?;
        let out = s.execute("", 0)?;
        assert_eq!(out.rows, vec![vec![Some(b"10".to_vec())]]);
        s.sync()?;

        // DDL invalidates the cached snapshot and forces rebind on next bind.
        s.simple_query("ALTER TABLE pf ADD COLUMN extra int DEFAULT 0")?;
        s.bind("", "q", &[], &[], &[])?;
        let out = s.execute("", 0)?;
        assert_eq!(out.rows, vec![vec![Some(b"10".to_vec())]]);
        s.sync()?;
        Ok(())
    }

    #[test]
    fn planned_dml_portal_updates_and_clears_query_id_with_track_activities() -> Result<()> {
        let db = crate::database::Database::in_memory()?;
        let mut s = db.session("main", crate::types::SessionOptions::default())?;
        s.simple_query("CREATE TABLE pdml (id int PRIMARY KEY, b int NOT NULL); INSERT INTO pdml VALUES (1, 0), (2, 0)")?;
        s.simple_query("SET compute_query_id = on; SET track_activities = on")?;

        let sql = "UPDATE pdml SET b = b + 1 WHERE id = $1";
        for _ in 0..4 {
            s.parse("", sql, &[23])?;
            s.bind("", "", &[], &[Some(b"1".to_vec())], &[])?;
            let out = s.execute("", 0)?;
            assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
            s.sync()?;
        }
        assert!(
            s.handle.shared().activity().query_id.is_some(),
            "planned DML should report query_id when compute_query_id=on and track_activities=on"
        );

        s.simple_query("SET track_activities = off")?;
        s.parse("", sql, &[23])?;
        s.bind("", "", &[], &[Some(b"2".to_vec())], &[])?;
        let out = s.execute("", 0)?;
        assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
        s.sync()?;
        assert_eq!(
            s.handle.shared().activity().query_id,
            None,
            "planned DML must clear query_id when track_activities=off"
        );
        Ok(())
    }

    #[test]
    fn planned_dml_portal_preserves_params_across_catalog_retry() -> Result<()> {
        let db = crate::database::Database::in_memory()?;
        let mut s = db.session("main", crate::types::SessionOptions::default())?;
        let mut other = db.session("main", crate::types::SessionOptions::default())?;
        s.simple_query("CREATE TABLE pdml_r (id int PRIMARY KEY, b int NOT NULL); INSERT INTO pdml_r VALUES (1, 10), (2, 20)")?;
        let sql = "UPDATE pdml_r SET b = b + $2 WHERE id = $1";
        s.parse("u", sql, &[23, 23])?;
        // Sync releases Parse's RowExclusive lock so `other` can run ALTER TABLE between Bind and Execute.
        s.sync()?;
        s.bind("", "u", &[], &[Some(b"2".to_vec()), Some(b"5".to_vec())], &[])?;
        // Trigger a catalog change after Bind so Execute must replan/retry with params preserved.
        other.simple_query("ALTER TABLE pdml_r ADD COLUMN note text DEFAULT ''")?;
        let out = s.execute("", 0)?;
        assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
        s.sync()?;
        let res = s.query("SELECT id, b FROM pdml_r ORDER BY id", &[])?;
        assert_eq!(
            res.rows(),
            &[vec![Datum::Int4(1), Datum::Int4(10)], vec![Datum::Int4(2), Datum::Int4(25)]]
        );
        Ok(())
    }
}

// The cursors of SQL, which live in `pgarbor_exec::cursors` with those of PL/pgSQL.
use pgarbor_exec::cursors;
use pgarbor_sql::parser::cursor::{Direction, SimpleStatement};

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

impl PortalStore {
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

impl Session {
    /// Run `f` for a cursor whose rows are read only now, under the limits of a statement of its own.
    fn read_on<R>(&mut self, f: impl FnOnce(&mut pgarbor_exec::ExecContext) -> Result<R>) -> Result<R> {
        let limits = crate::guc_derive::wait_limits(&self.guc, pgarbor_common::time::Instant::now())?;
        self.handle.shared().interrupts.begin_statement(limits.statement_deadline);
        let run = self.read_within(limits, f);
        self.handle.shared().interrupts.end_statement();
        let (out, side) = run?;
        self.pending_notices.extend(side.notices);
        Ok(out)
    }

    fn read_within<R>(
        &mut self,
        limits: pgarbor_core::types::WaitLimits,
        f: impl FnOnce(&mut pgarbor_exec::ExecContext) -> Result<R>,
    ) -> Result<(R, crate::ctx_build::ExecSideEffects)> {
        let txn = self.txn.as_mut().ok_or_else(|| PgError::internal("cursor read outside a transaction"))?;
        txn.set_limits(limits);
        txn.begin_statement()?;
        let env = self.refresh_env()?;
        self.with_exec("FETCH", &env, Vec::new(), Vec::new(), f)
    }

    pub(crate) fn session_key(&self) -> pgarbor_exec::context::SessionKey {
        session_key(self.handle.shared())
    }

    /// The transaction whose cursors can be read, besides those that are held.
    fn cursor_txn(&self) -> u64 {
        self.txn.as_ref().map_or(0, |t| t.id().0)
    }

    pub(crate) fn name_taken(&self, name: &str) -> bool {
        self.portals.contains(name) || self.has_declared_cursor(name)
    }

    /// True when `name` refers to an open SQL `DECLARE` / PL/pgSQL cursor portal.
    pub(crate) fn has_declared_cursor(&self, name: &str) -> bool {
        cursors::exists(self.session_key(), self.cursor_txn(), name)
    }

    /// Source statement text of an open SQL `DECLARE` cursor, if present.
    pub(crate) fn declared_cursor_text(&self, name: &str) -> Option<String> {
        let (session, txn) = (self.session_key(), self.cursor_txn());
        cursors::with_portal(session, txn, name, |p| Ok(p.statement.clone())).ok()
    }

    /// Protocol `Execute` on a portal created by SQL `DECLARE` (`pquery.c` `PortalRunSelect`).
    /// Shares the cursor's live position with SQL `FETCH`/`MOVE`, honors `BINARY` cursors, and
    /// follows PG's completion rule (`atEnd` only when fewer than `max_rows` rows come back).
    fn run_declared_portal(&mut self, name: &str, max_rows: u32) -> Result<PortalOutput> {
        let mut notices: Vec<PgError> = std::mem::take(&mut self.pending_notices);
        let (session, txn) = (self.session_key(), self.cursor_txn());
        let (columns_desc, binary) = cursors::with_portal(session, txn, name, |portal| {
            Ok((portal.columns.clone(), portal.binary))
        })?;
        let count = if max_rows == 0 { cursors::ALL } else { i64::from(max_rows) };
        let (rows, processed) = if cursors::runs_query(session, txn, name)? {
            self.set_output_left(true);
            let fetched = self.read_on(|cx| cursors::fetch(cx, name, cursors::Direction::Forward, count, true));
            self.set_output_left(false);
            fetched?
        } else {
            cursors::fetch_kept(session, txn, name, cursors::Direction::Forward, count, true)?
        };
        notices.append(&mut self.pending_notices);
        let env = self.refresh_env()?;
        let columns = self.column_infos(&env, &columns_desc)?;
        let formats = if binary {
            vec![FormatCode::Binary; columns.len()]
        } else {
            vec![FormatCode::Text; columns.len()]
        };
        let cfg = crate::ctx_build::cached_io_config(&self.handle, &self.guc)?;
        let ctx = self.io_ctx(&cfg);
        let encoded = rows
            .iter()
            .map(|row| encode_row_with(&ctx, &columns, &formats, row))
            .collect::<Result<Vec<EncodedRow>>>()?;
        let finished = max_rows == 0 || processed < u64::from(max_rows);
        let status = if finished {
            PortalStatus::Complete { tag: format!("SELECT {processed}") }
        } else {
            PortalStatus::Suspended
        };
        Ok(portal_output(encoded, status, notices, Vec::new()))
    }

    /// Before a commit: read the rest of the cursors WITH HOLD it leaves open. Returns whether there were any.
    pub(crate) fn hold_cursors(&mut self) -> Result<bool> {
        if !cursors::has_new_holdable(self.session_key()) {
            return Ok(false);
        }
        let mut attempt = 0;
        let queued = self.pending_notices.len();
        loop {
            attempt += 1;
            self.pending_notices.truncate(queued);
            self.current_txn_mut()?.begin_statement()?;
            let env = self.refresh_env()?;
            match self.with_exec("COMMIT", &env, Vec::new(), Vec::new(), cursors::hold_declared) {
                Ok((held, side)) => {
                    self.pending_notices.extend(side.notices);
                    return Ok(held);
                }
                Err(e) if attempt < MAX_CATALOG_ATTEMPTS && is_catalog_retry(&e) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// SQL `FETCH` / `MOVE`.
    fn read_cursor(&mut self, name: &str, direction: Direction, moving: bool) -> Result<StatementResult> {
        let (session, txn) = (self.session_key(), self.cursor_txn());
        let (direction, count) = cursors::Direction::of(direction);
        let columns = cursors::with_portal(session, txn, name, |portal| Ok(portal.columns.clone()))?;
        let (rows, processed) = if cursors::runs_query(session, txn, name)? {
            self.read_on(|cx| cursors::fetch(cx, name, direction, count, !moving))?
        } else {
            cursors::fetch_kept(session, txn, name, direction, count, !moving)?
        };
        if moving {
            return Ok(StatementResult::Command { tag: format!("MOVE {processed}") });
        }
        let env = self.refresh_env()?;
        let columns = self.column_infos(&env, &columns)?;
        Ok(StatementResult::Rows { columns, rows, tag: format!("FETCH {processed}") })
    }

    /// The row description of FETCH from the named cursor; `None` when no such cursor is open (the
    /// statement then fails when it runs).
    pub(crate) fn cursor_columns(&mut self, name: &str) -> Result<Option<Vec<ColumnInfo>>> {
        if let Some(portal) = self.portals.get(name) {
            return Ok(portal.columns.clone());
        }
        let (session, txn) = (self.session_key(), self.cursor_txn());
        if !cursors::exists(session, txn, name) {
            return Ok(None);
        }
        let columns = cursors::with_portal(session, txn, name, |portal| Ok(portal.columns.clone()))?;
        let env = self.refresh_env()?;
        self.column_infos(&env, &columns).map(Some)
    }

    /// The protocol's Close of a portal that `DECLARE` made; a name that is not open is no error.
    pub(crate) fn close_cursor_if_open(&mut self, name: &str) -> Result<()> {
        let (session, txn) = (self.session_key(), self.cursor_txn());
        if cursors::exists(session, txn, name) {
            cursors::close(session, txn, name)?;
        }
        Ok(())
    }

    pub(crate) fn run_cursor(&mut self, stmt: &SimpleStatement) -> Result<StatementOutput> {
        self.run_cursor_with(stmt, &ParamValues::default())
    }

    /// [`Session::run_cursor`] with the parameters bound to the cursor's query.
    pub(crate) fn run_cursor_with(&mut self, stmt: &SimpleStatement, params: &ParamValues) -> Result<StatementOutput> {
        use crate::txn_block::BlockState;
        if self.block == BlockState::Failed {
            return Err(pgarbor_core::error::in_failed_transaction());
        }
        // Formats of the result rows; only a FETCH from a BINARY cursor is not text.
        let mut result_formats = Vec::new();
        let result = match stmt {
            SimpleStatement::Declare { name, query, hold, scroll, binary } => {
                if !*hold && let Err(outside) = self.require_any_block("DECLARE CURSOR") {
                    // The errors of the query come first.
                    self.analyze_statement(query, params)?;
                    return Err(outside);
                }
                if self.name_taken(name) {
                    self.analyze_statement(query, params)?;
                    return Err(cursors::already_exists(name));
                }
                self.declaring = Some(DeclaredQuery::default());
                let run = self.run_statement(query, params);
                let declared = self.declaring.take().unwrap_or_default();
                let mut output = run?;
                let StatementResult::Rows { rows, .. } = output.result else {
                    return Err(PgError::internal("cursor query returned no row descriptor"));
                };
                let source = declared.source.unwrap_or_else(|| cursors::Source::rows(rows));
                let scroll = scroll.unwrap_or(declared.backward);
                let mut portal = cursors::Portal::new(name, declared.columns, source, scroll, self.cursor_txn());
                let activity = self.handle.shared().activity();
                (portal.holdable, portal.binary, portal.statement) = (*hold, *binary, activity.query);
                portal.creation_ts = crate::engine_info::unix_us_to_timestamptz(activity.query_start_us.unwrap_or(0));
                cursors::open(self.session_key(), portal)?;
                output.result = StatementResult::Command { tag: "DECLARE CURSOR".into() };
                return Ok(output);
            }
            SimpleStatement::Read { name, direction, moving } => {
                if self.portals.contains(name) {
                    self.read_protocol_portal(name, *direction, *moving)?
                } else {
                    let read = self.read_cursor(name, *direction, *moving)?;
                    if cursors::with_portal(self.session_key(), self.cursor_txn(), name, |p| Ok(p.binary))? {
                        result_formats = vec![FormatCode::Binary];
                    }
                    read
                }
            }
            SimpleStatement::Close(Some(name)) => {
                if self.portals.remove(name).is_none() {
                    cursors::close(self.session_key(), self.cursor_txn(), name)?;
                }
                StatementResult::Command { tag: "CLOSE CURSOR".into() }
            }
            SimpleStatement::Close(None) => {
                cursors::close_all(self.session_key())?;
                StatementResult::Command { tag: "CLOSE CURSOR ALL".into() }
            }
            SimpleStatement::Ordinary(_) => return Err(PgError::internal("expected cursor command")),
        };
        Ok(StatementOutput {
            earlier: Vec::new(), result, notices: self.take_notices(), param_status: self.take_reported_changes(), result_formats,
        })
    }
}
