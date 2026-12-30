//! Row conversion and insertion loop for `COPY FROM`.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::InsertSpec;
use pgarbor_sql::ir::stmt::CopyLogVerbosity;
use pgarbor_sql::ir::{BoundExpr, CopyFormat};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::dml_insert;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::TableDesc;
use crate::{after, eval, eval_cast};

use super::exec::{
    check_header, field_datum, field_is_null, is_soft_input_error, printable, Place,
};
use super::parse::csv_field;
use super::{bad_format, col_of, shown, verify_fields, CopyChannel, Fmt, Parsed, RawField, Reader};

/// What turns the fields of one record into values: of COPY FROM, and of a file_fdw scan.
pub(super) struct InputColumns<'a> {
    pub(super) td: &'a TableDesc,
    pub(super) attnums: &'a [i16],
    /// Default expressions of the copied columns, for the DEFAULT marker.
    pub(super) marker_defaults: &'a [Option<BoundExpr>],
    pub(super) fmt: &'a Fmt<'a>,
}

impl InputColumns<'_> {
    /// Values of the copied columns; `None` when `ON_ERROR ignore` skips the row.
    pub(super) fn values(
        &self,
        ex: &mut Executor,
        fields: &[RawField],
        place: &mut Place,
        skipped: &mut u64,
    ) -> Result<Option<Vec<Datum>>> {
        let opts = self.fmt.opts;
        if fields.len() > self.attnums.len() {
            return Err(bad_format("extra data after last expected column"));
        }
        let mut values: Vec<Datum> = Vec::with_capacity(self.attnums.len());
        for (i, a) in self.attnums.iter().enumerate() {
            let col = col_of(self.td, *a)?;
            let Some(f) = fields.get(i) else {
                return Err(bad_format(format!("missing data for column \"{}\"", col.name)));
            };
            if opts.convert_selectively.as_ref().is_some_and(|sel| !sel.contains(a)) {
                // PG `NextCopyFrom`: the field of a column that convert_selectively leaves out is ignored
                // and the column stays NULL, without a conversion.
                values.push(Datum::Null);
                continue;
            }
            if f.default_marker {
                let Some(default) = self.marker_defaults.get(i).and_then(Option::as_ref) else {
                    return Err(bad_format("unexpected default marker in COPY data")
                        .with_detail(format!("Column \"{}\" has no default value.", col.name)));
                };
                values.push(eval::eval(ex, default, &[])?);
                continue;
            }
            let is_null = field_is_null(self.fmt, *a, f);
            place.column = Some((col.name.clone(), (!is_null).then(|| shown(self.fmt, &f.bytes))));
            let raw = if is_null { Ok(Datum::Null) } else { field_datum(&ex.se().io_ctx(), self.fmt, col.ty, f) };
            let converted = match raw {
                Ok(v) => eval_cast::check_domain_input(ex, col.ty, &v).map(|()| v),
                Err(e) if is_soft_input_error(&e) && !pgarbor_types::native_io::reports_hard(&e) => {
                    Err(eval_cast::DomainCheckError::Soft(e))
                }
                Err(e) => Err(eval_cast::DomainCheckError::Hard(e)),
            };
            place.note_notices(ex.se(), &self.td.name, self.fmt.format == CopyFormat::Binary);
            match converted {
                Ok(v) => values.push(v),
                Err(eval_cast::DomainCheckError::Soft(_)) if opts.on_error_ignore => {
                    *skipped += 1;
                    if opts.log_verbosity == CopyLogVerbosity::Verbose {
                        let value = if is_null { "null input".to_string() } else { format!("\"{}\"", printable(&shown(self.fmt, &f.bytes))) };
                        ex.cx.notice(PgError::notice(format!(
                            "skipping row due to data type incompatibility at line {} for column \"{}\": {value}",
                            place.line, col.name
                        )).with_context_line(format!("COPY {}", self.td.name)));
                        place.noted += 1;
                    }
                    if let Some(limit) = opts.reject_limit {
                        // PG checks the limit after the row, with no column in hand.
                        place.column = None;
                        if *skipped > limit.unsigned_abs() {
                            return Err(PgError::new(
                                SqlState::INVALID_TEXT_REPRESENTATION,
                                format!("skipped more than REJECT_LIMIT ({limit}) rows due to data type incompatibility"),
                            ));
                        }
                    }
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            }
            place.column = None;
        }
        Ok(Some(values))
    }
}

/// One COPY FROM statement.
pub(super) struct CopyFrom<'a> {
    pub(super) td: &'a TableDesc,
    pub(super) attnums: &'a [i16],
    pub(super) spec: &'a InsertSpec,
    /// Default expressions of the copied columns, for the DEFAULT marker.
    pub(super) marker_defaults: Vec<Option<BoundExpr>>,
    pub(super) where_expr: Option<&'a BoundExpr>,
    pub(super) fmt: &'a Fmt<'a>,
    /// Rows skipped by `ON_ERROR ignore`.
    pub(super) skipped: u64,
    /// Rows left out by the `WHERE` clause.
    pub(super) excluded: u64,
    /// The progress entry this COPY publishes (`pg_stat_progress_copy`), without the counts.
    pub(super) progress: pgarbor_core::session::CopyProgress,
}

impl CopyFrom<'_> {
    /// Values of the copied columns; `None` when `ON_ERROR ignore` skips the row.
    fn row_values(&mut self, ex: &mut Executor, fields: &[RawField], place: &mut Place) -> Result<Option<Vec<Datum>>> {
        let from = InputColumns { td: self.td, attnums: self.attnums, marker_defaults: &self.marker_defaults, fmt: self.fmt };
        from.values(ex, fields, place, &mut self.skipped)
    }

    /// PG `CopyFrom` `insertMethod == CIM_SINGLE`: a BEFORE row INSERT trigger, or a volatile default
    /// (`nextval` excepted) of a column the COPY fills, or a volatile WHERE, makes each row go in alone.
    /// Otherwise the rows are inserted in batches and an index conflict has no line text.
    fn single_row_insert(&self, cx: &ExecContext) -> bool {
        const NEXTVAL_PROC_OID: Oid = 1574;
        let volatile = |e: &BoundExpr| {
            e.volatility_with(&mut |f| (f.func == NEXTVAL_PROC_OID).then_some(Volatility::Immutable)) == Volatility::Volatile
        };
        self.td.kind == pgarbor_catalog::model::RelKind::View
            || crate::triggers::has_row_before(cx, self.td.oid, pgarbor_catalog::model::TriggerEvent::Insert)
            || self.spec.defaults.iter().any(|(_, e)| volatile(e))
            || self.marker_defaults.iter().flatten().any(volatile)
            || self.where_expr.is_some_and(|w| w.volatility() == Volatility::Volatile)
    }

    /// Convert, filter and insert one record; `false` when nothing was inserted.
    fn copy_row(&mut self, ex: &mut Executor, fields: &[RawField], place: &mut Place) -> Result<bool> {
        let Some(values) = self.row_values(ex, fields, place)? else {
            // PG `NextCopyFrom` computes the unlisted columns' defaults even for a row that
            // `ON_ERROR ignore` then skips, so volatile ones (serial) advance.
            for (_, default) in self.spec.defaults.iter() {
                eval::eval(ex, default, &[])?;
            }
            return Ok(false);
        };
        let row = dml_insert::assemble_row(ex, self.td, self.spec, &values)?;
        if let Some(w) = self.where_expr {
            let prev = std::mem::replace(&mut ex.rt.in_copy_where, true);
            let ok = eval::eval_qual(ex, w, &row);
            ex.rt.in_copy_where = prev;
            if !ok? { self.excluded += 1; return Ok(false); }
        }
        let event = pgarbor_catalog::model::object::TriggerEvent::Insert;
        if self.td.kind == pgarbor_catalog::model::RelKind::View {
            // PG `CopyFrom`: a view's row goes to its INSTEAD OF INSERT row triggers, which store it.
            crate::triggers::instead_of_row(ex.cx, self.td, None, Some(row))?;
            return Ok(true);
        }
        if self.td.kind == pgarbor_catalog::model::RelKind::PartitionedTable {
            // Only the partition's triggers fire: the table's own were cloned to it.
            let root = crate::tabledesc::table_desc(&*ex.cx, self.td.oid)?;
            let (leaf, row) = crate::partition::route(ex, root, row)?;
            let Some(row) = dml_insert::before_routed_insert(ex, &leaf, row)? else { return Ok(false) };
            let stored = crate::partition::convert_row(&leaf, self.td, &row);
            dml_insert::insert_row(ex, &leaf, row)?;
            crate::triggers::record_change(ex.cx, self.td, event, None, Some(&stored));
            return Ok(true);
        }
        let Some(row) = dml_insert::before_insert(ex, self.td, row)? else { return Ok(false) };
        crate::triggers::record_change(ex.cx, self.td, event, None, Some(&row));
        dml_insert::insert_row(ex, self.td, row)?;
        Ok(true)
    }

    pub(super) fn run(&mut self, cx: &mut ExecContext, input: &mut dyn CopyChannel, client: bool) -> Result<u64> {
        let binary = self.fmt.format == CopyFormat::Binary;
        let mut reader = Reader::new(client);
        if binary {
            reader.read_binary_header(input)?;
        }
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        ex.output_command()?;
        crate::triggers::before_statement(ex.cx, self.td.oid, pgarbor_catalog::model::TriggerEvent::Insert, &[])?;
        let mut count = 0u64;
        let mut ticks = 0u32;
        let mut header = self.fmt.opts.header && !binary;
        let mut published = self.progress;
        ex.cx.se.services.publish_copy_progress(Some(published));
        let single_insert = self.single_row_insert(ex.cx);
        loop {
            let next = reader.next_record(input, self.fmt, self.attnums.len());
            let mut place = Place {
                line: reader.line,
                record: reader.record.take(),
                column: None,
                noted: ex.se().notices.borrow().len(),
            };
            if let Some((_, col)) = reader.bad_field.and_then(|i| self.attnums.get(i).map(|a| (i, col_of(self.td, *a)))) {
                place.column = Some((col?.name.clone(), None));
            }
            let done = match next {
                Ok(None | Some(Parsed::Eod)) if header && self.fmt.opts.header_match => {
                    // An empty input has an empty header line.
                    place.record.get_or_insert_with(String::new);
                    let empty = [csv_field(Vec::new(), true, self.fmt)];
                    check_header(self.td, self.attnums, self.fmt, &empty[..self.attnums.len().min(1)]).map(|()| true)
                }
                Ok(None | Some(Parsed::Eod)) => Ok(true),
                Ok(Some(Parsed::Row(fields))) if header => {
                    header = false;
                    if self.fmt.opts.header_match {
                        verify_fields(self.fmt, &fields)
                            .and_then(|()| check_header(self.td, self.attnums, self.fmt, &fields))
                            .map(|()| false)
                    } else {
                        Ok(false)
                    }
                }
                Ok(Some(Parsed::Row(fields))) => {
                    ex.tick(&mut ticks)?;
                    let copied = verify_fields(self.fmt, &fields).and_then(|()| self.copy_row(&mut ex, &fields, &mut place));
                    place.note_notices(ex.se(), &self.td.name, binary);
                    copied.map(|inserted| {
                        count += u64::from(inserted);
                        false
                    })
                }
                Err(e) => Err(e),
            };
            let done = done.map_err(|e| {
                // PostgreSQL inserts in batches unless `single_row_insert` says each row goes in alone, so
                // an index conflict is found after the line's text is gone.
                if matches!(e.sqlstate, SqlState::UNIQUE_VIOLATION | SqlState::EXCLUSION_VIOLATION) && !single_insert {
                    place.record = None;
                    place.column = None;
                }
                e.with_context_line(place.describe(&self.td.name, binary))
            });
            // Published before the statement triggers run, which read it (PG reports it the same way).
            published.bytes_processed = reader.bytes_read;
            published.tuples_processed = count;
            published.tuples_excluded = self.excluded;
            published.tuples_skipped = self.skipped;
            ex.cx.se.services.publish_copy_progress(Some(published));
            if done? {
                break;
            }
        }
        if self.skipped > 0 && self.fmt.opts.log_verbosity != CopyLogVerbosity::Silent {
            let rows = if self.skipped == 1 { "row was" } else { "rows were" };
            ex.cx.notice(PgError::notice(format!("{} {rows} skipped due to data type incompatibility", self.skipped)));
        }
        crate::triggers::queue_after_statement(ex.cx, self.td.oid, pgarbor_catalog::model::TriggerEvent::Insert, &[])?;
        after::finish_query(ex.cx)?;
        Ok(count)
    }
}
