//! The trigger functions of extensions: `lo` (`lo.c`), `tcn` (`tcn.c`) and the `spi` modules
//! `moddatetime`, `autoinc`, `insert_username` and `refint`.

use pgarbor_catalog::model::{Function, Trigger, TriggerEvent, TriggerTiming};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::spi::{self, SpiResult};
use crate::tabledesc::TableDesc;

/// The symbols of those functions.
pub(crate) const SYMBOLS: &[&str] = &[
    "autoinc",
    "check_foreign_key",
    "check_primary_key",
    "insert_username",
    "lo_manage",
    "moddatetime",
    "triggered_change_notification",
];

/// Whether `f` is one of them, as an extension declares it.
pub(crate) fn is_contrib(f: &Function) -> bool {
    f.language == pgarbor_catalog::builtin::LANG_C && f.probin.is_none() && SYMBOLS.contains(&f.body.as_str())
}

/// The error of a call that is not a trigger's.
pub(crate) fn called_directly(symbol: &str) -> PgError {
    match symbol {
        "triggered_change_notification" => {
            PgError::new(SqlState(*b"39P01"), format!("{symbol}: must be called as trigger"))
        }
        "autoinc" => internal("not fired by trigger manager".into()),
        _ => internal(format!("{symbol}: not fired by trigger manager")),
    }
}

/// One firing. Rows have every column of the table, dropped ones included.
struct Event<'a> {
    trigger: &'a Trigger,
    table: &'a TableDesc,
    event: TriggerEvent,
    old: Option<&'a [Datum]>,
    new: Option<&'a [Datum]>,
}

pub(crate) fn call(
    cx: &mut ExecContext,
    function: &Function,
    trigger: &Trigger,
    table: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    updated: &[i16],
) -> Result<Option<Vec<Datum>>> {
    let firing = Event { trigger, table, event, old, new };
    let _depth = crate::plfunc::DepthGuard::enter(crate::plfunc::TRIGGER_FRAME)?;
    cx.check_interrupts()?;
    let row = crate::plfunc::with_function_context(cx, function, |cx| {
        // The function is volatile: its queries see what has been written so far.
        let caller_view = cx.stmt.view.take();
        let out = match function.body.as_str() {
            "autoinc" => autoinc(cx, &firing),
            "check_foreign_key" => check_foreign_key(cx, &firing),
            "check_primary_key" => check_primary_key(cx, &firing),
            "insert_username" => insert_username(cx, &firing),
            "lo_manage" => lo_manage(cx, &firing, updated),
            "moddatetime" => moddatetime(cx, &firing),
            _ => notify(cx, &firing),
        };
        cx.stmt.view = caller_view;
        out
    })?;
    // Like every trigger result, the row has the live columns only.
    Ok(row.map(|row| table.cols.iter().zip(row).filter(|(c, _)| !c.dropped).map(|(_, v)| v).collect()))
}

/// C's `elog(ERROR)`.
fn internal(message: String) -> PgError {
    PgError::new(SqlState::INTERNAL_ERROR, message)
}

fn triggered(message: String) -> PgError {
    PgError::new(SqlState(*b"09000"), message)
}

fn run(cx: &mut ExecContext, sql: &str, args: &[(Datum, TypeId)]) -> Result<SpiResult> {
    let (values, types): (Vec<Datum>, Vec<TypeId>) = args.iter().cloned().unzip();
    let results = spi::in_own_snapshot(cx, |cx| spi::run_text(cx, sql, &types, &values)).map_err(|mut e| {
        // PostgreSQL reports what these statements raise without naming them.
        let line = format!("SQL statement \"{sql}\"");
        e.context = e.context.take().and_then(|c| {
            let kept = c.strip_suffix(&line).unwrap_or(&c).trim_end_matches('\n');
            (!kept.is_empty()).then(|| kept.to_string())
        });
        e
    })?;
    results.into_iter().last().ok_or_else(|| PgError::internal("a trigger's query has no result"))
}

fn value(cx: &mut ExecContext, sql: &str, args: &[(Datum, TypeId)]) -> Result<Datum> {
    let row = run(cx, sql, args)?.rows.into_iter().next();
    Ok(row.and_then(|r| r.into_iter().next()).unwrap_or(Datum::Null))
}

impl Event<'_> {
    fn before(&self) -> bool {
        self.trigger.timing == TriggerTiming::Before
    }

    fn after(&self) -> bool {
        self.trigger.timing == TriggerTiming::After
    }

    /// `tg_trigtuple`: the old row of an update or delete, the new row of an insert.
    fn first(&self) -> &[Datum] {
        self.old.or(self.new).unwrap_or_default()
    }

    /// The row an insert or update is about to have.
    fn last(&self) -> &[Datum] {
        self.new.or(self.old).unwrap_or_default()
    }

    /// `SPI_fnumber`, as a slot.
    fn column(&self, name: &str) -> Option<usize> {
        self.table.cols.iter().position(|c| !c.dropped && c.name == name)
    }

    fn ty(&self, slot: usize) -> TypeId {
        self.table.cols.get(slot).map_or(TypeId::of(oids::UNKNOWN), |c| c.ty)
    }

    /// `SPI_getvalue`.
    fn text(&self, cx: &ExecContext, row: &[Datum], slot: usize) -> Result<Option<String>> {
        let value = row.get(slot).unwrap_or(&Datum::Null);
        pgarbor_types::io::output_opt(&cx.se.io_ctx(), self.ty(slot), value)
    }
}

fn set(row: &[Datum], slot: usize, value: Datum) -> Vec<Datum> {
    let mut row = row.to_vec();
    if let Some(at) = row.get_mut(slot) {
        *at = value;
    }
    row
}

/// The checks the `spi` functions share: a row-level BEFORE trigger of an insert or update.
fn before_row(e: &Event, function: &str, updates_only: bool) -> Result<()> {
    let fail = |what: &str| Err(internal(format!("{function}{what}")));
    let prefix = if function.is_empty() { "" } else { ": " };
    if !e.trigger.row {
        return fail(&format!("{prefix}must be fired for row"));
    }
    if !e.before() {
        return fail(&format!("{prefix}must be fired before event"));
    }
    match e.event {
        TriggerEvent::Update => Ok(()),
        TriggerEvent::Insert if !updates_only => Ok(()),
        TriggerEvent::Insert => fail(&format!("{prefix}cannot process INSERT events")),
        _ => fail(&format!("{prefix}cannot process DELETE events")),
    }
}

/// The slot of the only argument of the trigger.
fn one_column(e: &Event, expected: &str) -> Result<(usize, String)> {
    let table = &e.table.name;
    let [column] = e.trigger.args.as_slice() else {
        return Err(internal(expected.to_string()));
    };
    let slot = e.column(column).ok_or_else(|| triggered(format!("\"{table}\" has no attribute \"{column}\"")))?;
    Ok((slot, column.clone()))
}

fn moddatetime(cx: &mut ExecContext, e: &Event) -> Result<Option<Vec<Datum>>> {
    before_row(e, "moddatetime", true)?;
    let table = &e.table.name;
    let (slot, column) = one_column(e, &format!("moddatetime ({table}): A single argument was expected"))?;
    let now = match e.ty(slot).oid {
        oids::TIMESTAMP => value(cx, "SELECT 'now'::pg_catalog.timestamp", &[])?,
        oids::TIMESTAMPTZ => value(cx, "SELECT 'now'::pg_catalog.timestamptz", &[])?,
        _ => {
            let message = format!("attribute \"{column}\" of \"{table}\" must be type TIMESTAMP or TIMESTAMPTZ");
            return Err(triggered(message));
        }
    };
    Ok(Some(set(e.last(), slot, now)))
}

fn insert_username(cx: &mut ExecContext, e: &Event) -> Result<Option<Vec<Datum>>> {
    before_row(e, "insert_username", false)?;
    let table = &e.table.name;
    let (slot, column) = one_column(e, &format!("insert_username ({table}): one argument was expected"))?;
    if e.ty(slot).oid != oids::TEXT {
        return Err(triggered(format!("attribute \"{column}\" of \"{table}\" must be type TEXT")));
    }
    let user = value(cx, "SELECT CURRENT_USER::pg_catalog.text", &[])?;
    Ok(Some(set(e.last(), slot, user)))
}

fn autoinc(cx: &mut ExecContext, e: &Event) -> Result<Option<Vec<Datum>>> {
    before_row(e, "", false)?;
    let table = &e.table.name;
    let args = &e.trigger.args;
    if args.is_empty() || !args.len().is_multiple_of(2) {
        return Err(internal(format!("autoinc ({table}): even number gt 0 of arguments was expected")));
    }
    let mut row = e.last().to_vec();
    for pair in args.chunks_exact(2) {
        let (column, sequence) = (&pair[0], &pair[1]);
        let slot = e.column(column).ok_or_else(|| triggered(format!("\"{table}\" has no attribute \"{column}\"")))?;
        if e.ty(slot).oid != oids::INT4 {
            return Err(triggered(format!("attribute \"{column}\" of \"{table}\" must be type INT4")));
        }
        if matches!(row.get(slot), Some(Datum::Int4(n)) if *n != 0) {
            continue;
        }
        let mut next = || -> Result<i32> {
            let sql = "SELECT pg_catalog.nextval($1::pg_catalog.regclass)";
            match value(cx, sql, &[(Datum::text(sequence.as_str()), TypeId::of(oids::TEXT))])? {
                Datum::Int8(n) => Ok(n as i32),
                _ => Err(PgError::internal("nextval did not return a bigint")),
            }
        };
        let mut number = next()?;
        if number == 0 {
            number = next()?;
        }
        row = set(&row, slot, Datum::Int4(number));
    }
    Ok(Some(row))
}

/// The key of `row` in the columns `names`, with its types; `None` when one of them is null.
fn key(e: &Event, row: &[Datum], names: &[String]) -> Result<Option<Vec<(usize, Datum, TypeId)>>> {
    let mut key = Vec::with_capacity(names.len());
    for name in names {
        let slot = e.column(name).ok_or_else(|| {
            let message = format!("there is no attribute \"{name}\" in relation \"{}\"", e.table.name);
            PgError::new(SqlState::UNDEFINED_COLUMN, message)
        })?;
        match row.get(slot) {
            Some(value) if !value.is_null() => key.push((slot, value.clone(), e.ty(slot))),
            _ => return Ok(None),
        }
    }
    Ok(Some(key))
}

/// `a = $1 and b = $2 `
fn condition(columns: &[String]) -> String {
    let terms: Vec<String> = columns.iter().enumerate().map(|(i, c)| format!("{c} = ${} ", i + 1)).collect();
    terms.join("and ")
}

fn check_primary_key(cx: &mut ExecContext, e: &Event) -> Result<Option<Vec<Datum>>> {
    let fail = |what: &str| Err(internal(format!("check_primary_key: {what}")));
    if !e.trigger.row {
        return fail("must be fired for row");
    }
    if !e.after() {
        return fail("must be fired by AFTER trigger");
    }
    if e.event == TriggerEvent::Delete {
        return fail("cannot process DELETE events");
    }
    let args = &e.trigger.args;
    if args.len() % 2 != 1 {
        return fail("odd number of arguments should be specified");
    }
    let keys = args.len() / 2;
    let (relation, referenced) = (&args[keys], &args[keys + 1..]);
    let row = e.last();
    let Some(key) = key(e, row, &args[..keys])? else { return Ok(Some(row.to_vec())) };
    let values: Vec<(Datum, TypeId)> = key.into_iter().map(|(_, v, t)| (v, t)).collect();
    let sql = format!("select 1 from {relation} where {}", condition(referenced));
    if run(cx, &sql, &values)?.rows.is_empty() {
        let detail = format!(
            "Trigger \"{}\" found tuple referencing non-existent key in \"{relation}\".",
            e.trigger.name
        );
        return Err(triggered("tuple references non-existent key".into()).with_detail(detail));
    }
    Ok(Some(row.to_vec()))
}

fn check_foreign_key(cx: &mut ExecContext, e: &Event) -> Result<Option<Vec<Datum>>> {
    let fail = |what: String| Err(internal(format!("check_foreign_key: {what}")));
    if !e.trigger.row {
        return fail("must be fired for row".into());
    }
    if e.event == TriggerEvent::Insert {
        return fail("cannot process INSERT events".into());
    }
    if !e.after() {
        return fail("must be fired by AFTER trigger".into());
    }
    let old = e.first();
    let new = if e.event == TriggerEvent::Update { e.new } else { None };
    let args = &e.trigger.args;
    if args.len() < 5 {
        return fail(format!("too short {} (< 5) list of arguments", args.len()));
    }
    let references: i32 = args[0].trim().parse().map_err(|_| {
        let message = format!("invalid input syntax for type integer: \"{}\"", args[0]);
        PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, message)
    })?;
    let Ok(references @ 1..) = usize::try_from(references) else {
        return fail(format!("{references} (< 1) number of references specified"));
    };
    let action = args[1].bytes().next().unwrap_or(0).to_ascii_lowercase();
    if !matches!(action, b'r' | b'c' | b's') {
        return fail(format!("invalid action {}", args[1]));
    }
    let rest = &args[2..];
    let keys = rest.len().saturating_sub(references) / references.saturating_add(1);
    if keys == 0 || rest.len() != references + keys * (references + 1) {
        return fail(format!("invalid number of arguments {} for {references} references", args.len()));
    }
    let (names, tables) = rest.split_at(keys);
    let after = new.map(<[Datum]>::to_vec).unwrap_or_else(|| old.to_vec());
    let Some(key) = key(e, old, names)? else { return Ok(Some(after)) };
    if let Some(new) = new {
        let mut equal = true;
        for (slot, ..) in &key {
            let (was, is) = (e.text(cx, old, *slot)?, e.text(cx, new, *slot)?);
            equal &= is.is_some() && was == is;
        }
        if equal {
            return Ok(Some(after));
        }
    }
    let values: Vec<(Datum, TypeId)> = key.iter().map(|(_, v, t)| (v.clone(), *t)).collect();
    // Every statement is built before the first one runs.
    let mut statements = Vec::with_capacity(references);
    for reference in tables.chunks_exact(keys + 1) {
        let (relation, columns) = (&reference[0], &reference[1..]);
        let mut sql = match (action, new) {
            (b'r', _) => format!("select 1 from {relation} where "),
            (b'c', Some(new)) => {
                let mut assignments = Vec::with_capacity(keys);
                for (column, (slot, ..)) in columns.iter().zip(&key) {
                    let value = e.text(cx, new, *slot)?.map_or_else(|| "NULL".into(), |v| quote_literal(&v));
                    assignments.push(format!(" {column} = {value} "));
                }
                format!("update {relation} set {} where ", assignments.join(", "))
            }
            (b'c', None) => format!("delete from {relation} where "),
            _ => {
                let assignments: Vec<String> = columns.iter().map(|c| format!("{c} = null")).collect();
                format!("update {relation} set {} where ", assignments.join(", "))
            }
        };
        sql.push_str(&condition(columns));
        statements.push((relation, sql));
    }
    for (relation, sql) in statements {
        let done = run(cx, &sql, &values)?;
        if action == b'r' {
            if !done.rows.is_empty() {
                let message = format!("\"{}\": tuple is referenced in \"{relation}\"", e.trigger.name);
                return Err(triggered(message));
            }
            continue;
        }
        let operation = match (action, new) {
            (b'c', Some(_)) => "updated",
            (b'c', None) => "deleted",
            _ => "set to null",
        };
        let message =
            format!("{}: {} tuple(s) of {relation} are {operation}", e.trigger.name, done.processed);
        cx.notice(PgError::notice(message).with_severity(Severity::Notice));
    }
    Ok(Some(after))
}

fn lo_manage(cx: &mut ExecContext, e: &Event, updated: &[i16]) -> Result<Option<Vec<Datum>>> {
    let name = &e.trigger.name;
    if !e.trigger.row {
        return Err(internal(format!("{name}: must be fired for row")));
    }
    let Some(column) = e.trigger.args.first() else {
        return Err(internal(format!("{name}: no column name provided in the trigger definition")));
    };
    let slot = e.column(column).ok_or_else(|| internal(format!("{name}: column \"{column}\" does not exist")))?;
    let attnum = e.table.cols.get(slot).map(|c| c.attnum);
    let row = match e.event {
        TriggerEvent::Update => e.last(),
        _ => e.first(),
    };
    let was = e.text(cx, e.first(), slot)?;
    let replaced = e.event == TriggerEvent::Update && attnum.is_some_and(|n| updated.contains(&n)) && {
        let is = e.text(cx, row, slot)?;
        is != was
    };
    if (replaced || e.event == TriggerEvent::Delete)
        && let Some(object) = was {
            // `atooid`
            let object: Oid = object.parse().unwrap_or(0);
            value(cx, "SELECT pg_catalog.lo_unlink($1)", &[(Datum::Oid(object), TypeId::of(oids::OID))])?;
        }
    Ok(Some(row.to_vec()))
}

/// `quote_literal_cstr`.
fn quote_literal(value: &str) -> String {
    let quoted = value.replace('\'', "''");
    if quoted.contains('\\') {
        format!("E'{}'", quoted.replace('\\', "\\\\"))
    } else {
        format!("'{quoted}'")
    }
}

/// `strcpy_quoted`
fn quoted(text: &str, quote: char) -> String {
    format!("{quote}{}{quote}", text.replace(quote, &format!("{quote}{quote}")))
}

fn notify(cx: &mut ExecContext, e: &Event) -> Result<Option<Vec<Datum>>> {
    let violated =
        |what: &str| PgError::new(SqlState(*b"39P01"), format!("triggered_change_notification: {what}"));
    if !e.after() {
        return Err(violated("must be called after the change"));
    }
    if !e.trigger.row {
        return Err(violated("must be called for each row"));
    }
    let operation = match e.event {
        TriggerEvent::Insert => 'I',
        TriggerEvent::Update => 'U',
        _ => 'D',
    };
    let channel = match e.trigger.args.as_slice() {
        [] => "tcn",
        [channel] => channel.as_str(),
        _ => return Err(violated("must not be called with more than one parameter")),
    };
    let Some(primary) = e.table.primary_index().filter(|i| i.valid) else {
        return Err(violated("must be called on a table with a primary key"));
    };
    let mut payload = format!("{},{operation}", quoted(&e.table.name, '"'));
    for key in &primary.keys {
        let slot = key.column.and_then(|n| e.table.cols.iter().position(|c| c.attnum == n));
        let slot = slot.ok_or_else(|| PgError::internal("a primary key column is not in its table"))?;
        let value = e.text(cx, e.first(), slot)?.unwrap_or_default();
        let column = e.table.cols.get(slot).map_or("", |c| c.name.as_str());
        payload.push_str(&format!(",{}={}", quoted(column, '"'), quoted(&value, '\'')));
    }
    let text = |s: &str| (Datum::text(s), TypeId::of(oids::TEXT));
    value(cx, "SELECT pg_catalog.pg_notify($1, $2)", &[text(channel), text(&payload)])?;
    Ok(None)
}
