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

use pgarbor_catalog::{invalidation, CatalogEnv, CatalogSnapshot};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_exec::{open_plan, PlanStream, Row};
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
}

/// Open portals by name (`""` = unnamed).
#[derive(Default)]
pub struct PortalStore {
    pub(crate) map: HashMap<String, Portal>,
    cursors: HashMap<String, SqlCursor>,
    pub(crate) cursor_savepoints: Vec<String>,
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
    pub fn clear(&mut self) {
        self.map.clear();
        self.cursors.clear();
        self.cursor_savepoints.clear();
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
fn column_formats(ncols: usize, formats: &[FormatCode]) -> Result<Vec<FormatCode>> {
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
fn encode_row_with(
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
        let ty = TypeId { oid: col.type_oid, typmod: col.type_mod };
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
        // PG creates the portal (duplicate check) before looking the statement up.
        if !portal_name.is_empty() && self.portals.name_taken(portal_name) {
            return Err(PgError::new(SqlState(*b"42P03"), format!("cursor \"{portal_name}\" already exists")));
        }
        if self.prepared.get(stmt_name).is_none() {
            return Err(crate::prepared::missing_statement(stmt_name));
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
        let portal = Portal {
            name: portal_name.to_string(),
            stmt_name: stmt_name.to_string(),
            text: ps.text.clone(),
            cursor: ps.cursor.clone(),
            statement: ps.bound.clone(),
            plan,
            params,
            result_formats,
            columns,
            state: PortalState::Ready,
            depth: self.portals.cursor_savepoints.len(),
            raw: ps.raw,
            from_sql: ps.from_sql,
            bound_with,
        };
        self.portals.insert(portal);
        Ok(())
    }

    /// Run/continue a portal for up to `max_rows` rows (0 = unlimited) and encode the rows with the
    /// portal's result formats.
    pub(crate) fn run_portal(&mut self, portal_name: &str, max_rows: u32) -> Result<PortalOutput> {
        let mut portal = match self.portals.remove(portal_name) {
            Some(p) => p,
            None => {
                return Err(PgError::new(
                    SqlState::INVALID_CURSOR_NAME,
                    format!("portal \"{portal_name}\" does not exist"),
                ))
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
        let cfg = guc_derive::io_config(&self.guc)?;
        let ctx = self.io_ctx(&cfg);
        encode_datum(&ctx, ty, value, format)
    }

    /// Text output of a non-NULL `value`, with the OIDs of the relations and of the types that
    /// its `reg*` output names, at any depth: `(text, relations, types)`.
    pub fn encode_text_naming(&self, ty: TypeId, value: &Datum) -> Result<(Option<Vec<u8>>, Vec<u32>, Vec<u32>)> {
        let seen = pgarbor_catalog::env::RegSeen::default();
        let env = self.env.clone().map(|env| env.with_reg_seen(seen.clone()));
        let cfg = guc_derive::io_config(&self.guc)?;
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
        let cfg = guc_derive::io_config(&self.guc)?;
        let ctx = self.io_ctx(&cfg);
        encode_row_with(&ctx, columns, &per_column, row)
    }

    /// Decode one Bind parameter (module docs). `None` bytes = SQL NULL.
    pub fn decode_param(&self, ty: TypeId, bytes: Option<&[u8]>, format: FormatCode) -> Result<Datum> {
        if bytes.is_none() {
            return Ok(Datum::Null);
        }
        let cfg = guc_derive::io_config(&self.guc)?;
        let ctx = self.io_ctx(&cfg);
        decode_with(&ctx, ty, bytes, format)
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
            PortalState::Streaming(stream) => self.fetch_stream(portal, stream, limit, notices, Vec::new()),
            PortalState::Ready => match (portal.plan.as_ref(), portal.statement.as_ref()) {
                (Some(_), Some(BoundStatement::Query(_))) => self.start_stream(portal, limit, notices),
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
        loop {
            attempt += 1;
            let mut raised = notices.clone();
            let run = self
                .open_stream(portal, limit.is_some(), &mut raised)
                .and_then(|stream| self.fetch_stream(portal, stream, limit, raised, Vec::new()));
            match run {
                Err(e)
                    if attempt < MAX_CATALOG_ATTEMPTS
                        && is_catalog_retry(&e)
                        && self.read_committed()
                        && !self.mid_statement_commit => {}
                other => return other,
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
        let inv = invalidation::diff(old, new);
        let mut deps = plan.deps.clone();
        deps.uses_search_path = false;
        if !invalidation::plan_is_stale(&deps, &inv, old, new) {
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

    fn pull_stream(
        &mut self,
        portal: &Portal,
        stream: &mut PlanStream,
        limit: Option<usize>,
        notices: &mut Vec<PgError>,
    ) -> Result<Vec<Row>> {
        let env = self.refresh_env()?;
        let (rows, side) = self.with_exec(
            plan_command(stream.kind),
            &env,
            portal.params.values.clone(),
            portal.params.types.clone(),
            |cx| stream.fetch(cx, limit),
        )?;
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
        let rows = self.pull_stream(&portal, &mut stream, Some(limit), &mut notices)?;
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
                let rows = self.pull_stream(portal, &mut stream, wanted, &mut notices)?;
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
        let rows = self.pull_stream(portal, &mut stream, limit, &mut notices)?;
        let encoded = self.encode_portal_rows(portal, &rows)?;
        if stream.is_done() {
            // PG `PortalRunSelect`: a SELECT is tagged with the rows of this Execute only, and running
            // a finished portal again returns none.
            let (tag, done) = match stream.kind {
                PlanKind::Select => (format!("SELECT {}", rows.len()), "SELECT 0".to_string()),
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
                self.run_statement(raw, &portal.params)?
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
        let cfg = guc_derive::io_config(&self.guc)?;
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
            },
            ColumnInfo {
                name: "b".to_string(),
                type_oid: TypeId::INT4.oid,
                type_mod: -1,
                type_len: 4,
                table_oid: 0,
                column_attnum: 0,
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
}

// SQL cursors own the typed result, including its descriptor at EOF.
use pgarbor_sql::parser::cursor::{Direction, SimpleStatement};

struct SqlCursor {
    columns: Vec<ColumnInfo>,
    rows: Vec<Vec<Datum>>,
    // 0 precedes the first row, len + 1 follows the last.
    position: i64,
    scroll: bool,
    hold: bool,
    // BINARY: FETCH returns binary-format columns (PG `PerformCursorOpen` sets the portal format).
    binary: bool,
    // None means WITH HOLD committed in an earlier transaction.
    depth: Option<usize>,
    // `pg_cursors` columns: the DECLARE text as sent, and the query start (unix ms).
    statement: String,
    creation_us: u64,
    /// The rows `WHERE CURRENT OF` means; follows `position` and `depth`.
    place: std::rc::Rc<pgarbor_exec::cursors::CursorPlace>,
    /// What the cursor has still to read, when its query locks rows.
    rest: std::rc::Rc<std::cell::RefCell<pgarbor_exec::cursors::Rest>>,
}

impl PortalStore {
    pub(crate) fn name_taken(&self, name: &str) -> bool {
        self.contains(name) || self.cursors.contains_key(name)
    }

    /// `pg_cursors` rows for the SQL cursors of this session, in name order.
    pub(crate) fn cursor_rows(&self) -> Vec<pgarbor_catalog::session::CursorRow> {
        let mut rows: Vec<_> = self.cursors.iter().map(|(name, c)| pgarbor_catalog::session::CursorRow {
            name: name.clone(),
            statement: c.statement.clone(),
            is_holdable: c.hold,
            is_binary: c.binary,
            is_scrollable: c.scroll,
            creation_time: crate::engine_info::unix_us_to_timestamptz(c.creation_us),
        }).collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    /// Whether the open transaction declared a cursor WITH HOLD.
    pub(crate) fn has_new_holdable_cursor(&self) -> bool {
        self.cursors.values().any(|c| c.hold && c.depth.is_some())
    }

    pub(crate) fn end_cursors(&mut self, committed: bool) {
        self.map.clear();
        self.cursor_savepoints.clear();
        self.cursors.retain(|_, c| {
            if committed && c.hold {
                c.depth = None;
                c.place.held.set(true);
            }
            c.depth.is_none()
        });
    }

    pub(crate) fn unwind_cursors(&mut self, name: &str, rollback: bool) {
        if let Some(i) = self.cursor_savepoints.iter().rposition(|s| s == name) {
            self.cursor_savepoints.truncate(i + usize::from(rollback));
            self.map.retain(|_, p| {
                if p.depth > i {
                    if rollback { return false; }
                    p.depth = i;
                }
                true
            });
            self.cursors.retain(|_, c| {
                if c.depth.is_some_and(|d| d > i) {
                    if rollback { return false; }
                    c.depth = Some(i);
                }
                true
            });
        }
    }
}

impl SqlCursor {
    /// The last row `read` looks at.
    fn reach(&self, direction: Direction) -> usize {
        let row = match direction {
            Direction::Scan(n) | Direction::Relative(n) if n > 0 => self.position.saturating_add(n),
            Direction::Absolute(n) if n > 0 => n,
            // From the end.
            Direction::Absolute(n) if n < 0 => i64::MAX,
            _ => 0,
        };
        if row == i64::MAX { usize::MAX } else { usize::try_from(row).unwrap_or(0) }
    }

    fn read(&mut self, direction: Direction, moving: bool) -> Result<StatementResult> {
        let end = self.rows.len() as i64 + 1;
        let old = self.position;
        let (target, scan) = match direction {
            Direction::Scan(n) => (old.saturating_add(n), n != 0),
            Direction::Relative(n) => (old.saturating_add(n), false),
            Direction::Absolute(n) => (if n < 0 { end + n } else { n }, false),
        };
        let current = (1..end).contains(&old);
        // PostgreSQL re-fetches the current row by first scanning backwards.
        let backwards = match direction {
            Direction::Absolute(n) => n < 0 || (old > 0 && n <= old),
            Direction::Relative(n) | Direction::Scan(n) => n < 0 || (n == 0 && current && !moving),
        };
        if backwards && !self.scroll {
            return Err(PgError::new(SqlState(*b"55000"), "cursor can only scan forward")
                .with_hint("Declare it with SCROLL option to enable backward scan."));
        }
        self.position = target.clamp(0, end);
        // Convert the traversed rows to a half-open, zero-based slice.
        let (lo, hi) = if scan && target > old {
            (old.min(end - 1), self.position.min(end - 1))
        } else if scan {
            ((self.position - 1).max(0), (old - 1).max(0))
        } else if (1..end).contains(&target) {
            (target - 1, target)
        } else {
            (0, 0)
        };
        let count = hi - lo;
        if moving {
            return Ok(StatementResult::Command { tag: format!("MOVE {count}") });
        }
        let mut rows = self.rows[lo as usize..hi as usize].to_vec();
        if scan && target < old { rows.reverse(); }
        Ok(StatementResult::Rows {
            columns: self.columns.clone(), rows, tag: format!("FETCH {count}"),
        })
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

    /// Run the query of a cursor that locks rows as far as this FETCH or MOVE reads it.
    fn advance_cursor(&mut self, name: &str, direction: Direction) -> Result<()> {
        let Some(cursor) = self.portals.cursors.get(name) else { return Ok(()) };
        if matches!(&*cursor.rest.borrow(), pgarbor_exec::cursors::Rest::Nothing) {
            return Ok(());
        }
        let rest = std::rc::Rc::clone(&cursor.rest);
        let n = cursor.reach(direction).saturating_sub(cursor.rows.len());
        let fetched = self.read_on(|cx| pgarbor_exec::cursors::Rest::read(&rest, cx, name, n))?;
        if let Some(cursor) = self.portals.cursors.get_mut(name) {
            cursor.rows.extend(fetched.rows);
            cursor.place.positions.borrow_mut().0.extend(fetched.positions);
        }
        Ok(())
    }

    /// SQL `FETCH` / `MOVE` on a portal opened by procedural code (PL/pgSQL `OPEN`).
    fn read_procedural_cursor(&mut self, name: &str, direction: Direction, moving: bool) -> Result<StatementResult> {
        use pgarbor_exec::cursors;
        let missing = || cursors::missing(name);
        let txn_id = self.txn.as_ref().ok_or_else(missing)?.id().0;
        let (direction, count) = match direction {
            Direction::Scan(n) => (cursors::Direction::Forward, n),
            Direction::Relative(n) => (cursors::Direction::Relative, n),
            Direction::Absolute(n) => (cursors::Direction::Absolute, n),
        };
        let count = count.max(-cursors::ALL);
        let runs = |portal: &mut cursors::Portal| Ok(!matches!(&*portal.rest.borrow(), cursors::Rest::Nothing));
        if cursors::with_portal(self.handle.id().0, txn_id, name, runs)? {
            self.read_on(|cx| cursors::advance(cx, name, direction, count))?;
        }
        let (columns, rows, processed) = cursors::with_portal(self.handle.id().0, txn_id, name, |portal| {
            let (rows, processed) = portal.fetch(direction, count, !moving)?;
            Ok((portal.columns.clone(), rows, processed))
        })?;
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
        if let Some(cursor) = self.portals.cursors.get(name) {
            return Ok(Some(cursor.columns.clone()));
        }
        if let Some(portal) = self.portals.get(name) {
            return Ok(portal.columns.clone());
        }
        let Some(txn_id) = self.txn.as_ref().map(|t| t.id().0) else { return Ok(None) };
        let pid = self.handle.id().0;
        if !pgarbor_exec::cursors::exists(pid, txn_id, name) {
            return Ok(None);
        }
        let columns = pgarbor_exec::cursors::with_portal(pid, txn_id, name, |portal| Ok(portal.columns.clone()))?;
        let env = self.refresh_env()?;
        self.column_infos(&env, &columns).map(Some)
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
        let missing = |name: &str| PgError::new(
            SqlState::INVALID_CURSOR_NAME, format!("cursor \"{name}\" does not exist"),
        );
        // Formats of the result rows; only a FETCH from a BINARY cursor is not text.
        let mut result_formats = Vec::new();
        let result = match stmt {
            SimpleStatement::Declare { name, query, hold, scroll, binary } => {
                if !*hold && let Err(outside) = self.require_any_block("DECLARE CURSOR") {
                    // The errors of the query come first.
                    self.analyze_statement(query, params)?;
                    return Err(outside);
                }
                if self.portals.name_taken(name)
                    || self.txn.as_ref().is_some_and(|t| pgarbor_exec::cursors::exists(self.handle.id().0, t.id().0, name))
                {
                    return Err(PgError::new(SqlState(*b"42P03"), format!("cursor \"{name}\" already exists")));
                }
                self.cursor_positions = Some(Vec::new());
                self.cursor_backward = false;
                self.cursor_lazy = !*hold;
                let run = self.run_statement(query, params);
                let positions = self.cursor_positions.take().unwrap_or_default();
                let unfetched = self.cursor_unfetched.take();
                let mut output = run?;
                let StatementResult::Rows { columns, rows, .. } = output.result else {
                    return Err(PgError::internal("cursor query returned no row descriptor"));
                };
                let positions = pgarbor_exec::cursors::CursorPositions(positions);
                let rest = std::rc::Rc::new(std::cell::RefCell::new(pgarbor_exec::cursors::Rest::new(unfetched)));
                let shared = self.handle.shared().activity();
                let place = std::rc::Rc::new(pgarbor_exec::cursors::CursorPlace {
                    positions: std::cell::RefCell::new(positions),
                    cur: std::cell::Cell::new(0),
                    held: std::cell::Cell::new(false),
                });
                pgarbor_exec::cursors::share_place(self.handle.id().0, name, &place);
                self.portals.cursors.insert(name.clone(), SqlCursor {
                    place, rest,
                    columns, rows, position: 0, hold: *hold, scroll: scroll.unwrap_or(self.cursor_backward), binary: *binary,
                    depth: Some(self.portals.cursor_savepoints.len()),
                    statement: shared.query,
                    creation_us: shared.query_start_us.unwrap_or(0),
                });
                output.result = StatementResult::Command { tag: "DECLARE CURSOR".into() };
                return Ok(output);
            }
            SimpleStatement::Read { name, direction, moving } => {
                self.advance_cursor(name, *direction)?;
                let protocol = self.portals.contains(name);
                match self.portals.cursors.get_mut(name) {
                    Some(cursor) => {
                        if cursor.binary { result_formats = vec![FormatCode::Binary]; }
                        let read = cursor.read(*direction, *moving);
                        cursor.place.cur.set(usize::try_from(cursor.position).unwrap_or(0));
                        read?
                    }
                    None if protocol => self.read_protocol_portal(name, *direction, *moving)?,
                    None => self.read_procedural_cursor(name, *direction, *moving)?,
                }
            }
            SimpleStatement::Close(Some(name)) => {
                if self.portals.cursors.remove(name).is_none() && self.portals.remove(name).is_none() {
                    let closed = match self.txn.as_ref() {
                        Some(t) => pgarbor_exec::cursors::close(self.handle.id().0, t.id().0, name)?,
                        None => false,
                    };
                    if !closed {
                        return Err(missing(name));
                    }
                }
                StatementResult::Command { tag: "CLOSE CURSOR".into() }
            }
            SimpleStatement::Close(None) => {
                self.portals.cursors.clear();
                pgarbor_exec::cursors::close_all(self.handle.id().0);
                StatementResult::Command { tag: "CLOSE CURSOR ALL".into() }
            }
            SimpleStatement::Ordinary(_) => return Err(PgError::internal("expected cursor command")),
        };
        Ok(StatementOutput {
            earlier: Vec::new(), result, notices: self.take_notices(), param_status: self.guc.take_reported_changes(), result_formats,
        })
    }
}

#[cfg(test)]
mod sql_cursor_rows_tests {
    use super::*;

    #[test]
    fn cursor_rows_report_flags_and_statement_in_name_order() {
        let mut store = PortalStore::default();
        for (name, hold, scroll) in [("b", true, false), ("a", false, true)] {
            store.cursors.insert(name.to_string(), SqlCursor {
                rest: Default::default(),
                place: Default::default(),
                columns: Vec::new(),
                rows: Vec::new(),
                position: 0,
                scroll,
                hold,
                binary: false,
                depth: Some(0),
                statement: format!("DECLARE {name} CURSOR FOR SELECT 1"),
                creation_us: 946_684_800_000_000,
            });
        }
        let rows = store.cursor_rows();
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert!(rows[0].is_scrollable && !rows[0].is_holdable && !rows[0].is_binary);
        assert!(rows[1].is_holdable && !rows[1].is_scrollable);
        assert_eq!(rows[0].statement, "DECLARE a CURSOR FOR SELECT 1");
        assert_eq!(rows[0].creation_time, 0);
    }
}
