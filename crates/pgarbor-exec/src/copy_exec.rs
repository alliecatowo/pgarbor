//! `COPY TO`, `COPY FROM` setup, error contexts, and `CopyRows` reader.
use std::rc::Rc;

use pgarbor_catalog::model::{acl_mode, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::context::PlannerState;
use pgarbor_plan::inline::FunctionInlining;
use pgarbor_plan::plan::{InsertSpec, Plan};
use pgarbor_plan::PlanContext;
use pgarbor_sql::binder::stored::spell_out_row;
use pgarbor_sql::ir::stmt::CopyLogVerbosity;
use pgarbor_sql::ir::{
    BoundCopy, BoundExpr, CopyDirection, CopyEndpoint, CopyFormat, CopyOptions, CopyTarget, ExprKind, TargetTable,
};
use pgarbor_types::context::IoCtx;
use pgarbor_types::io;
use pgarbor_types::text::encoding::{check_client_encoding, server_bytes, server_text};
use pgarbor_types::{Datum, TypeId};

use crate::build::open_plan;
use crate::context::{ExecContext, SessionEnv};
use crate::perm;
use crate::result::ExecResult;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{columns_to_input_refs, table_desc, TableDesc};

use super::from::{CopyFrom, InputColumns};
use super::parse::{csv_field, format_row, write_header, write_trailer, OutCol};
use super::{
    bad_format, col_of, pass_notices, session_codec, shown, verify_fields, CopyChannel, FileChannel, Fmt, Parsed,
    RawField, Reader, FETCH_BATCH, FLUSH_AT,
};

/// Where COPY TO writes: the client gets one message per row (the protocol promises that), a file gets
/// large writes.
struct Sink<'a> {
    out: &'a mut dyn CopyChannel,
    per_row: bool,
}

impl Sink<'_> {
    /// `buf` ends at a row boundary: send it if this sink is due.
    fn row_done(&mut self, se: &SessionEnv<'_>, buf: &mut Vec<u8>) -> Result<()> {
        if self.per_row {
            pass_notices(se, self.out)?;
        }
        if !buf.is_empty() && (self.per_row || buf.len() >= FLUSH_AT) {
            self.out.write_chunk(&buf[..])?;
            buf.clear();
        }
        Ok(())
    }

    /// Send what is left.
    fn finish(&mut self, se: &SessionEnv<'_>, buf: &mut Vec<u8>) -> Result<()> {
        if self.per_row {
            pass_notices(se, self.out)?;
        }
        if !buf.is_empty() {
            self.out.write_chunk(&buf[..])?;
            buf.clear();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// COPY TO
// ---------------------------------------------------------------------------------------------

pub(super) fn exec_copy_to(cx: &mut ExecContext, c: &BoundCopy, plan: Option<&Plan>, chan: &mut dyn CopyChannel) -> Result<ExecResult> {
    let fmt = Fmt::new(&c.options, session_codec(cx))?.for_output()?;
    let table_info = match &c.target {
        CopyTarget::Table { table, columns } => {
            let td = table_desc(cx, table.oid)?;
            let attnums: Vec<i16> = if columns.is_empty() {
                td.live_cols().map(|col| col.attnum).collect()
            } else {
                columns.clone()
            };
            for a in &attnums {
                col_of(&td, *a)?;
            }
            perm::require_relation_privilege(&cx.se, td.oid, acl_mode::SELECT, &attnums)?;
            crate::temp::check_not_other_temp(&cx.se.env, td.oid, "access")?;
            Some((td, attnums))
        }
        CopyTarget::Query(_) => None,
    };
    let mut file_out = match &c.endpoint {
        CopyEndpoint::File(p) => Some(FileChannel::create(p, cx.se.services.database_file().as_deref())?),
        _ => None,
    };
    let binary = fmt.format == CopyFormat::Binary;
    let count = match table_info {
        Some((td, attnums)) => {
            leaves_for_client(cx, &file_out);
            let mut sink = open_sink(&cx.se, &mut file_out, chan, binary, attnums.len())?;
            copy_to_table_rows(cx, &td, &attnums, &fmt, &mut sink)?
        }
        None => {
            let plan = plan.ok_or_else(|| PgError::internal("COPY (query) TO requires a planned query"))?;
            leaves_for_client(cx, &file_out);
            let mut sink = open_sink(&cx.se, &mut file_out, chan, binary, plan.output.len())?;
            copy_to_query_rows(cx, plan, &fmt, &mut sink)?
        }
    };
    Ok(ExecResult::command(format!("COPY {count}")))
}

/// Unless it goes to a file, the data goes to the client: the statement cannot be run again.
fn leaves_for_client(cx: &mut ExecContext, file: &Option<FileChannel>) {
    if file.is_none() {
        cx.txn.set_output_left(true);
    }
}

fn open_sink<'a>(
    se: &SessionEnv<'_>,
    file: &'a mut Option<FileChannel>,
    chan: &'a mut dyn CopyChannel,
    binary: bool,
    columns: usize,
) -> Result<Sink<'a>> {
    match file {
        Some(f) => Ok(Sink { out: f, per_row: false }),
        None => {
            pass_notices(se, chan)?;
            chan.start(CopyDirection::To, binary, columns)?;
            Ok(Sink { out: chan, per_row: true })
        }
    }
}

fn copy_to_table_rows(cx: &mut ExecContext, td: &TableDesc, attnums: &[i16], fmt: &Fmt, out: &mut Sink<'_>) -> Result<u64> {
    let (mut outcols, mut names, mut needed) = (Vec::with_capacity(attnums.len()), Vec::with_capacity(attnums.len()), vec![false; td.ncols()]);
    let mask = cx.masking().cloned();
    let mut mask_desc = Vec::with_capacity(if mask.is_some() { attnums.len() } else { 0 });
    for a in attnums {
        let col = col_of(td, *a)?;
        outcols.push(OutCol { idx: (*a - 1) as usize, ty: col.ty, force_quote: fmt.force_quote(*a) });
        names.push(col.name.clone());
        needed[(*a - 1) as usize] = true;
        if mask.is_some() { mask_desc.push(pgarbor_plan::plan::ColumnDesc { name: col.name.clone(), type_id: col.ty, table_oid: td.oid, column_attnum: *a }); }
    }
    if let Some(m) = mask.as_ref() { crate::execute::apply_result_masking(m, &mask_desc, &mut [], cx)?; }
    let masked_cols: Vec<OutCol> = outcols.iter().enumerate().map(|(i, c)| OutCol { idx: i, ty: c.ty, force_quote: c.force_quote }).collect();
    let mut buf: Vec<u8> = Vec::new();
    write_header(&mut buf, fmt, &names)?;
    if fmt.format != CopyFormat::Binary { out.row_done(&cx.se, &mut buf)?; }
    let (mut rt, mut cursor, mut count, mut ticks) = (Runtime::default(), HeapCursor::new(td.oid), 0u64, 0u32);
    let mut ex = Executor::new(&mut rt, cx);
    loop {
        ex.tick(&mut ticks)?;
        let Some((_rowid, row)) = cursor.next(&mut ex, td, Some(needed.as_slice()))? else { break };
        if let Some(m) = mask.as_ref() {
            let mut mrow = vec![outcols.iter().map(|c| row[c.idx].clone()).collect()];
            crate::execute::apply_result_masking(m, &mask_desc, &mut mrow, ex.cx)?;
            format_row(&ex.se().io_ctx(), fmt, &masked_cols, &mrow[0], &mut buf)?;
        } else {
            format_row(&ex.se().io_ctx(), fmt, &outcols, &row, &mut buf)?;
        }
        count += 1;
        out.row_done(ex.se(), &mut buf)?;
    }
    write_trailer(&mut buf, fmt);
    out.finish(ex.se(), &mut buf)?;
    Ok(count)
}

fn copy_to_query_rows(cx: &mut ExecContext, plan: &Plan, fmt: &Fmt, out: &mut Sink<'_>) -> Result<u64> {
    let outcols: Vec<OutCol> = plan
        .output
        .iter()
        .enumerate()
        .map(|(i, d)| {
            // FORCE_QUOTE names the query's output columns by their 1-based position.
            let force_quote = i16::try_from(i + 1).map_or(fmt.opts.force_quote_all, |attnum| fmt.force_quote(attnum));
            OutCol { idx: i, ty: d.type_id, force_quote }
        })
        .collect();
    let names: Vec<String> = plan.output.iter().map(|d| d.name.clone()).collect();
    let mut buf: Vec<u8> = Vec::new();
    write_header(&mut buf, fmt, &names)?;
    if fmt.format != CopyFormat::Binary {
        out.row_done(&cx.se, &mut buf)?;
    }

    let mut stream = open_plan(plan, cx)?;
    let mut count = 0u64;
    // The client gets each row before the next one is computed: what that one raises comes after it.
    let batch = if out.per_row { 1 } else { FETCH_BATCH };
    loop {
        let rows = stream.fetch_before_after(cx, Some(batch))?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            {
                let ctx = cx.se.io_ctx();
                format_row(&ctx, fmt, &outcols, row, &mut buf)?;
            }
            count += 1;
            out.row_done(&cx.se, &mut buf)?;
        }
    }
    // The statement's AFTER triggers run once its last row is out (PG: `AfterTriggerEndQuery`).
    stream.finish_after(cx)?;
    write_trailer(&mut buf, fmt);
    out.finish(&cx.se, &mut buf)?;
    Ok(count)
}

// ---------------------------------------------------------------------------------------------
// COPY FROM
// ---------------------------------------------------------------------------------------------

/// Rewrite `COPY FROM WHERE`: user cols -> `InputRef`, `ctid` -> const, keep other system cols.
fn prepare_copy_where(expr: BoundExpr, _table_oid: Oid) -> Result<BoundExpr> {
    const CTID_ATTNUM: i16 = -1;
    expr.transform(&mut |n: BoundExpr| match n.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum >= 1 => Ok(BoundExpr::input_ref((c.attnum - 1) as u32, n.ty)),
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum == CTID_ATTNUM => Ok(BoundExpr::new(ExprKind::Const(Datum::Int8(((u32::MAX as u64) << 16) as i64)), TypeId::TID)),
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum < 0 => Ok(BoundExpr { kind: ExprKind::Column(c), ty: n.ty, collation: n.collation }),
        ExprKind::Column(_) => Err(PgError::internal("could not bind stored expression: unexpected column reference")),
        ExprKind::OuterRef(_) | ExprKind::SubLink(_) | ExprKind::SubPlan(_) => Err(PgError::internal("could not bind stored expression: unexpected sub-query or outer reference")),
        kind => Ok(BoundExpr { kind, ty: n.ty, collation: n.collation }),
    })
}

pub(super) fn exec_copy_from(cx: &mut ExecContext, c: &BoundCopy, chan: &mut dyn CopyChannel) -> Result<ExecResult> {
    let (table, columns): (&TargetTable, &Vec<i16>) = match &c.target {
        CopyTarget::Table { table, columns } => (table.as_ref(), columns),
        CopyTarget::Query(_) => {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "COPY FROM a query is not supported"));
        }
    };
    let fmt = Fmt::new(&c.options, session_codec(cx))?;
    if fmt.format != CopyFormat::Binary {
        check_client_encoding(fmt.codec.client, fmt.codec.server)?;
    }
    // PG `CopyFrom` rejects FREEZE before it asks the wrapper of a foreign table for anything.
    if c.options.freeze && cx.se.env.snapshot().relation(table.oid).is_some_and(|r| r.kind == RelKind::ForeignTable) {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot perform COPY FREEZE on a foreign table"));
    }
    let td = table_desc(cx, table.oid)?;
    let attnums: Vec<i16> = if columns.is_empty() {
        table.live_columns().filter(|tc| tc.generated.is_none()).map(|tc| tc.attnum).collect()
    } else {
        columns.clone()
    };
    for a in &attnums {
        col_of(&td, *a)?;
    }
    perm::require_relation_privilege(&cx.se, td.oid, acl_mode::INSERT, &attnums)?;
    // Acquire the writer lock before consuming input, so a stale binding can retry.
    if !cx.txn.lock_relation(table.oid, pgarbor_core::locks::LockMode::RowExclusive, pgarbor_core::WaitPolicy::Block)? {
        return Err(crate::error::relation_lock_not_available(&table.name));
    }

    let spec = build_spec(table, &td, &attnums)?;
    // PG `BeginCopyFrom` plans the defaults it may use, so a constant one that cannot be computed fails
    // before any row is read.
    let marked = table.columns.iter().filter(|tc| fmt.default.is_some() && attnums.contains(&tc.attnum));
    let used = spec.defaults.iter().map(|(_, e)| e).chain(marked.filter_map(|tc| tc.default.as_ref()));
    plan_defaults(cx, used)?;
    let where_expr: Option<BoundExpr> = match &c.where_ {
        Some(w) => {
            let columns = table.columns.iter().map(|c| (c.name.as_str(), c.ty, c.dropped));
            let expanded = spell_out_row(w.clone(), table.oid, columns)?;
            Some(prepare_copy_where(expanded, table.oid)?)
        }
        None => None,
    };
    let mut file_in = match &c.endpoint {
        CopyEndpoint::File(p) => Some(FileChannel::open(p)?),
        _ => None,
    };
    // What `pg_stat_progress_copy` shows for this COPY: a file's size is known, a stream's is not.
    let progress = pgarbor_core::session::CopyProgress {
        relid: td.oid,
        from: true,
        from_file: file_in.is_some(),
        bytes_total: match &c.endpoint {
            CopyEndpoint::File(p) => std::fs::metadata(p).map_or(0, |m| m.len()),
            _ => 0,
        },
        ..Default::default()
    };
    let input: &mut dyn CopyChannel = match file_in.as_mut() {
        Some(f) => f,
        None => {
            pass_notices(&cx.se, chan)?;
            // Data goes to or comes from the client: the statement cannot be run again.
            cx.txn.set_output_left(true);
            chan.start(CopyDirection::From, fmt.format == CopyFormat::Binary, attnums.len())?;
            &mut *chan
        }
    };
    if c.options.freeze {
        check_freeze(cx, &td)?;
    }
    let mut marker_defaults = Vec::with_capacity(attnums.len());
    for a in &attnums {
        let default = table.columns.iter().find(|tc| tc.attnum == *a).and_then(|tc| tc.default.clone());
        marker_defaults.push(match default {
            Some(e) if fmt.default.is_some() => Some(columns_to_input_refs(e)?),
            _ => None,
        });
    }
    let mut copy = CopyFrom {
        td: &td,
        attnums: &attnums,
        spec: &spec,
        marker_defaults,
        where_expr: where_expr.as_ref(),
        fmt: &fmt,
        skipped: 0,
        excluded: 0,
        progress,
    };
    cx.stmt.written.push((td.oid, attnums.clone()));
    // A COPY run by a function is not part of the query that called it.
    let outer_changes = std::mem::take(&mut cx.stmt.changes);
    let outer_requeued = std::mem::take(&mut cx.stmt.requeued_after);
    cx.stmt.written.push((td.oid, attnums.clone()));
    let copied = copy.run(cx, input, !matches!(c.endpoint, CopyEndpoint::File(_)));
    cx.se.services.publish_copy_progress(None);
    cx.stmt.written.pop();
    cx.stmt.changes = outer_changes;
    cx.stmt.requeued_after = outer_requeued;
    cx.stmt.written.pop();
    let count = copied?;
    Ok(ExecResult::command(format!("COPY {count}")))
}

/// The insert pipeline for COPY: defaults of unlisted columns and stored generated columns.
/// Columns without a default stay NULL (`dml_insert::assemble_row`).
/// Fold the constant parts of `defaults`, for the errors that raises.
pub(crate) fn plan_defaults<'e>(cx: &ExecContext, defaults: impl Iterator<Item = &'e BoundExpr>) -> Result<()> {
    let ctx = PlanContext {
        env: &cx.se.env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::spi::plan_options(cx),
        rows_written: None,
        notices: Default::default(),
        functions: FunctionInlining::new(|| {
            Ok(crate::spi::bind_context(cx, &cx.se.env, &[], crate::spi::transform_null_equals(cx)).into())
        }),
    };
    let mut planner = PlannerState::new(&ctx);
    for default in defaults {
        pgarbor_plan::simplify::simplify_expr(&mut planner, default.clone())?;
    }
    ctx.notices.take().into_iter().for_each(|n| cx.se.notice(n));
    Ok(())
}

/// The conditions of `COPY FROM ... (FREEZE)` (PG `CopyFrom`): nobody may be able to see the table without
/// the rows. Rows here become visible with the commit either way, so nothing else depends on the option.
fn check_freeze(cx: &ExecContext, td: &TableDesc) -> Result<()> {
    if td.kind == RelKind::PartitionedTable {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot perform COPY FREEZE on a partitioned table"));
    }
    if !cx.se.services.cursors()?.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_TRANSACTION_STATE,
            "cannot perform COPY FREEZE because of prior transaction activity",
        ));
    }
    if !cx.txn.has_new_storage(td.oid) {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot perform COPY FREEZE because the table was not created or truncated in the current subtransaction",
        ));
    }
    Ok(())
}

fn build_spec(table: &TargetTable, td: &TableDesc, attnums: &[i16]) -> Result<InsertSpec> {
    let mut defaults = Vec::new();
    for tc in table.columns.iter() {
        if tc.dropped {
            continue;
        }
        if tc.generated.is_some() {
            continue;
        }
        if attnums.contains(&tc.attnum) {
            continue;
        }
        if let Some(expr) = &tc.default {
            defaults.push((tc.attnum, columns_to_input_refs(expr.clone())?));
        }
    }
    Ok(InsertSpec { columns: attnums.to_vec(), defaults, supplied_checks: Vec::new(), generated: td.stored_generated.clone(), on_conflict: None })
}

/// Is this field NULL (the null string, unless the FORCE options say otherwise)?
pub(super) fn field_is_null(fmt: &Fmt, attnum: i16, f: &RawField) -> bool {
    f.null_candidate && if f.quoted { fmt.force_null(attnum) } else { !fmt.force_not_null(attnum) }
}

/// Datum of one non-NULL input field, through the type's input or receive function.
pub(super) fn field_datum(ctx: &IoCtx<'_>, fmt: &Fmt, ty: TypeId, f: &RawField) -> Result<Datum> {
    match fmt.format {
        CopyFormat::Binary => io::recv(ctx, ty, &f.bytes),
        _ => {
            io::input(ctx, ty, &server_text(fmt.codec.server, &f.bytes)?)
        }
    }
}

/// Would PostgreSQL's input function report this error softly, so that `ON_ERROR ignore` can skip the row?
/// Those are errors about the value: data exceptions, domain constraints, unknown object and schema
/// names (3F000) and the size limits of a type (54000; the stack depth limit 54001 stays an error).
pub(super) fn is_soft_input_error(e: &PgError) -> bool {
    matches!(e.sqlstate.class(), "22" | "23" | "42") || matches!(&e.sqlstate.0, b"54000" | b"3F000")
}

/// Values in error contexts are cut like PG's `limit_printout_length`.
const MAX_COPY_DATA_DISPLAY: usize = 100;

pub(super) fn printable(text: &str) -> String {
    if text.len() <= MAX_COPY_DATA_DISPLAY {
        return text.to_string();
    }
    let mut end = MAX_COPY_DATA_DISPLAY;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Position in the input for error contexts (`CopyFromErrorCallback`).
pub(super) struct Place {
    pub(super) line: u64,
    pub(super) record: Option<String>,
    pub(super) column: Option<(String, Option<String>)>,
    /// Queued notices that already have their context.
    pub(super) noted: usize,
}

impl Place {
    pub(super) fn describe(&self, relation: &str, binary: bool) -> String {
        let at = format!("COPY {relation}, line {}", self.line);
        match (&self.column, &self.record) {
            (Some((name, _)), _) if binary => format!("{at}, column {name}"),
            (Some((name, Some(value))), _) => format!("{at}, column {name}: \"{}\"", printable(value)),
            (Some((name, None)), _) => format!("{at}, column {name}: null input"),
            (None, Some(record)) if !binary => format!("{at}: \"{}\"", printable(record)),
            _ => at,
        }
    }

    /// Add this place to the context of the notices raised since the last call.
    pub(super) fn note_notices(&mut self, se: &SessionEnv<'_>, relation: &str, binary: bool) {
        let mut queue = se.notices.borrow_mut();
        for notice in queue.iter_mut().skip(self.noted) {
            *notice = notice.clone().with_context_line(self.describe(relation, binary));
        }
        self.noted = queue.len();
    }
}

/// `HEADER MATCH`: the header fields must be the names of the copied columns.
pub(super) fn check_header(td: &TableDesc, attnums: &[i16], fmt: &Fmt, fields: &[RawField]) -> Result<()> {
    if attnums.is_empty() && !fields.is_empty() {
        return Err(bad_format("extra data after last expected column"));
    }
    if fields.len() != attnums.len() {
        return Err(bad_format(format!(
            "wrong number of fields in header line: got {}, expected {}",
            fields.len(),
            attnums.len()
        )));
    }
    for (i, (f, a)) in fields.iter().zip(attnums).enumerate() {
        let expected = &col_of(td, *a)?.name;
        let n = i + 1;
        if f.null_candidate && !f.quoted {
            return Err(bad_format(format!(
                "column name mismatch in header line field {n}: got null value (\"{}\"), expected \"{expected}\"",
                fmt.opts.null_string
            )));
        }
        if f.bytes != *server_bytes(fmt.codec.server, expected) {
            return Err(bad_format(format!(
                "column name mismatch in header line field {n}: got \"{}\", expected \"{expected}\"",
                shown(fmt, &f.bytes)
            )));
        }
    }
    Ok(())
}

/// The reading half of COPY FROM, a row at a time (PG `BeginCopyFrom` / `NextCopyFrom`), for file_fdw.
pub(crate) struct CopyRows {
    td: Rc<TableDesc>,
    attnums: Vec<i16>,
    marker_defaults: Vec<Option<BoundExpr>>,
    options: CopyOptions,
    reader: Reader,
    started: bool,
    header: bool,
    skipped: u64,
    ticks: u32,
    done: bool,
}

impl CopyRows {
    pub(crate) fn new(td: Rc<TableDesc>, attnums: Vec<i16>, marker_defaults: Vec<Option<BoundExpr>>, options: CopyOptions) -> CopyRows {
        let header = options.header && options.format != CopyFormat::Binary;
        CopyRows { td, attnums, marker_defaults, options, reader: Reader::new(false), started: false, header, skipped: 0, ticks: 0, done: false }
    }

    /// The columns the input holds.
    pub(crate) fn attnums(&self) -> &[i16] {
        &self.attnums
    }

    /// The values of the next row of `input`, one for each of [`Self::attnums`].
    pub(crate) fn next(&mut self, ex: &mut Executor, input: &mut dyn CopyChannel) -> Result<Option<Vec<Datum>>> {
        let fmt = Fmt::new(&self.options, session_codec(ex.cx))?;
        let binary = fmt.format == CopyFormat::Binary;
        if !std::mem::replace(&mut self.started, true) {
            if binary {
                self.reader.read_binary_header(input)?;
            } else {
                check_client_encoding(fmt.codec.client, fmt.codec.server)?;
            }
        }
        let from = InputColumns { td: &self.td, attnums: &self.attnums, marker_defaults: &self.marker_defaults, fmt: &fmt };
        while !self.done {
            ex.tick(&mut self.ticks)?;
            let next = self.reader.next_record(input, &fmt, self.attnums.len());
            let mut place = Place {
                line: self.reader.line,
                record: self.reader.record.take(),
                column: None,
                noted: ex.se().notices.borrow().len(),
            };
            if let Some(a) = self.reader.bad_field.and_then(|i| self.attnums.get(i)) {
                place.column = Some((col_of(&self.td, *a)?.name.clone(), None));
            }
            let row = match next {
                Ok(None | Some(Parsed::Eod)) => {
                    self.done = true;
                    if std::mem::take(&mut self.header) && fmt.opts.header_match {
                        place.record.get_or_insert_with(String::new);
                        let empty = [csv_field(Vec::new(), true, &fmt)];
                        check_header(&self.td, &self.attnums, &fmt, &empty[..self.attnums.len().min(1)]).map(|()| None)
                    } else {
                        Ok(None)
                    }
                }
                Ok(Some(Parsed::Row(fields))) if self.header => {
                    self.header = false;
                    if fmt.opts.header_match {
                        verify_fields(&fmt, &fields)
                            .and_then(|()| check_header(&self.td, &self.attnums, &fmt, &fields))
                            .map(|()| None)
                    } else {
                        Ok(None)
                    }
                }
                Ok(Some(Parsed::Row(fields))) => {
                    let row = verify_fields(&fmt, &fields).and_then(|()| from.values(ex, &fields, &mut place, &mut self.skipped));
                    place.note_notices(ex.se(), &self.td.name, binary);
                    row
                }
                Err(e) => Err(e),
            };
            match row.map_err(|e| e.with_context_line(place.describe(&self.td.name, binary)))? {
                Some(values) => return Ok(Some(values)),
                None if self.done
                    && self.skipped > 0 && fmt.opts.log_verbosity != CopyLogVerbosity::Silent => {
                        let rows = if self.skipped == 1 { "row was" } else { "rows were" };
                        ex.cx.notice(PgError::notice(format!("{} {rows} skipped due to data type incompatibility", self.skipped)));
                    }
                None => {}
            }
        }
        Ok(None)
    }
}
