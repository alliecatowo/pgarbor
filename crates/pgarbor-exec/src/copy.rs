//! `COPY` execution and the text/CSV/binary row codecs (lease EXE-41). PG: `commands/copy.c`,
//! `copyfrom.c`, `copyto.c`, `copyfromparse.c`. Bound form: `pgarbor_sql::ir::BoundCopy`.
//!
//! ## Channel
//! `COPY ... FROM STDIN` / `TO STDOUT` talk to the client through a [`CopyChannel`] supplied by the
//! session (the wire layer's CopyData stream, or an in-memory buffer for embedded use):
//! `read_chunk()` returns the next chunk of COPY data (any size, may split lines/fields) or `None`
//! at end of data (CopyDone / EOF); `write_chunk(bytes)` sends data (a row per call is fine).
//! File endpoints (`COPY t FROM '/path'`) use `std::fs` (superuser or role `pg_read_server_files` /
//! `pg_write_server_files`; otherwise 42501 `permission denied to COPY from a file` with DETAIL
//! `Only roles with privileges of the "pg_read_server_files" role may COPY from a file.`; `TO`
//! analog `pg_write_server_files`); PROGRAM endpoints: 0A000.
//!
//! ## `execute_copy(cx, c, plan, chan)`
//! Privileges first (`perm::require_relation_privilege`: `SELECT` for TO, `INSERT` for FROM, with the listed columns).
//! * `CopyDirection::To` with `CopyTarget::Table{table, columns}`: scan the table (`HeapCursor`) and emit
//!   the listed columns (`columns` attnums; empty = all live columns in attnum order); with
//!   `CopyTarget::Query(_)` the caller passes the planned query (`plan`) and rows come from `open_plan`.
//!   Text values via `pgarbor_types::io::output` with the session `IoConfig`. `header` writes the column
//!   names first (CSV/text). Tag `COPY n`.
//! * `From`: parse the input into rows of the listed columns, evaluate DEFAULTs of unlisted columns
//!   (`TargetTable` defaults: bound exprs over the target; use `eval_standalone` after
//!   `columns_to_input_refs`), apply `where_` (over the full row, FALSE/NULL skips), run
//!   `dml_insert::insert_row` for each row (all constraints, indexes, FKs; end-of-statement
//!   `after::finish_query` once). BATCH row ids per chunk of rows. Tag `COPY n`.
//!
//! ## Text format rules (`CopyFormat::Text`, delimiter default TAB, null string `\N`)
//! Rows end with `\n` (accept `\r\n`/`\r` on input only if consistent; PG complains
//! `literal carriage return found in data` HINT `Use "\r" to represent carriage return.` for stray
//! CRs). Escapes on input: `\b \f \n \r \t \v`, `\\`, `\<delim>`, octal `\ooo` (1-3 digits), hex `\xhh`
//! (1-2 digits); any other `\c` is `c`. On output backslash and the delimiter, `\n`, `\r`, `\t`... are
//! escaped as `\\`, `\<delim>`... (`\n`, `\r`, `\t`, `\b`, `\f`, `\v`) and control characters < 0x20
//! as `\ooo`? (PG escapes `\b \f \n \r \t \v` and backslash/delimiter only). A field equal to the null
//! string is NULL (input, unquoted); NULL is written as the null string. End-of-data marker `\.` on a
//! line by itself ends the data (the rest of a client's stream is read and ignored); in CSV it is data. Column count errors: 22P04 `missing data for column "b"` / `extra
//! data after last expected column`. Invalid values: the type input error (22P02 `invalid input syntax
//! for type integer: "x"`). Errors about a row carry the context `COPY t, line 3, column a: "x"` or
//! `COPY t, line 3: "the line"`.
//!
//! ## Options that change the row pipeline
//! * `DEFAULT 'marker'`: an unquoted field equal to the marker takes the column default.
//! * `HEADER MATCH`: the header line must name the copied columns in order.
//! * `ON_ERROR ignore`: a row whose input conversion fails is skipped (`REJECT_LIMIT` bounds how many;
//!   `LOG_VERBOSITY` selects the NOTICEs). Constraint violations are still errors.
//!
//! ## CSV (`CopyFormat::Csv`, delimiter `,`, quote `"`, escape = quote, null string empty)
//! Standard RFC4180 with PG's rules: quoted fields may contain delimiters/newlines; an unquoted field
//! equal to the null string is NULL, a quoted one is not (unless FORCE_NULL); output quotes a field if it
//! contains delimiter, quote, `\n`, `\r`, equals the null string, or (CSV) is the empty string?? (PG
//! quotes the empty string only when null string is not empty; and `\.` alone); FORCE_QUOTE columns
//! (`force_quote`, `force_quote_all`) always quoted except NULLs; FORCE_NOT_NULL `force_not_null` makes
//! an unquoted empty/null-string field an empty string instead of NULL; FORCE_NULL `force_null` the reverse
//! for quoted. HEADER: skip the first line on input / write it on output.
//!
//! ## Binary (`CopyFormat::Binary`)
//! Signature `PGCOPY\n\377\r\n\0`, i32 flags (0), i32 extension length (0); per row i16 field count then
//! per field i32 length (-1 NULL) + `io::send` bytes; trailer i16 -1. Input uses `io::recv`.
//! Errors: 22P04 `COPY file signature not recognized`, `invalid COPY file header`, etc.
use std::rc::Rc;
use std::borrow::Cow;
use std::io::{Read, Write};

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::{acl_mode, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::inline::FunctionInlining;
use pgarbor_plan::plan::{InsertSpec, Plan};
use pgarbor_plan::context::PlannerState;
use pgarbor_plan::PlanContext;
use pgarbor_sql::ir::stmt::CopyLogVerbosity;
use pgarbor_sql::ir::{BoundCopy, BoundExpr, CopyDirection, CopyEndpoint, CopyFormat, CopyOptions, CopyTarget, ExprKind, TargetTable};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::context::IoCtx;
use pgarbor_types::io;
use pgarbor_types::text::encoding::{
    announced_length, check_client_encoding, encoding_id, is_server_encoding, server_bytes, server_text, TextCodec,
};
use pgarbor_types::{Datum, TypeId};

use crate::build::open_plan;
use crate::context::{reaches_client, ExecContext, SessionEnv};
use crate::dml_insert;
use crate::eval;
use crate::after;
use crate::eval_cast;
use crate::perm;
use crate::result::ExecResult;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use pgarbor_sql::binder::stored::spell_out_row;
use pgarbor_sql::TABLEOID_ATTNUM;
use crate::tabledesc::{columns_to_input_refs, table_desc, ColDesc, TableDesc};

/// Byte channel between COPY and the client (module docs).
// CONTRACT
pub trait CopyChannel {
    /// The COPY passed its checks and is about to exchange data with the client (PG `ReceiveCopyBegin` /
    /// `SendCopyBegin`): direction, binary format, and the number of columns. Called once per statement,
    /// before the first read or write; never called for file endpoints.
    fn start(&mut self, _direction: CopyDirection, _binary: bool, _columns: usize) -> Result<()> {
        Ok(())
    }
    /// Next chunk of COPY data; `None` = end of data.
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>>;
    /// Send COPY data to the client: one data row per call (the text/CSV header line is a row of its own; the
    /// binary header travels with the first row or the trailer).
    fn write_chunk(&mut self, data: &[u8]) -> Result<()>;
    /// Take the notices raised so far, to send them in order with the data. A channel that cannot carry
    /// notices leaves them in `queue`, and they are reported with the statement's result.
    fn notices(&mut self, _queue: &mut Vec<PgError>) -> Result<()> {
        Ok(())
    }
}

/// Offer the notices raised so far to a client's channel ([`CopyChannel::notices`]).
fn pass_notices(se: &SessionEnv<'_>, chan: &mut dyn CopyChannel) -> Result<()> {
    let mut queue = se.notices.borrow_mut();
    if queue.is_empty() {
        return Ok(());
    }
    let min = se.guc.get("client_min_messages").unwrap_or_default();
    queue.retain(|n| reaches_client(n.severity, &min));
    chan.notices(&mut queue)
}

/// An in-memory channel: `input` is consumed by `read_chunk` (single chunk), `output` collects writes.
#[derive(Debug, Default)]
pub struct MemChannel {
    pub input: Option<Vec<u8>>,
    pub output: Vec<u8>,
}

impl CopyChannel for MemChannel {
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.input.take())
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.output.extend_from_slice(data);
        Ok(())
    }
}

/// Execute a bound COPY (module docs). `plan` is required for `CopyTarget::Query`.
pub fn execute_copy(
    cx: &mut ExecContext,
    c: &BoundCopy,
    plan: Option<&Plan>,
    chan: &mut dyn CopyChannel,
) -> Result<ExecResult> {
    // PG `DoCopy` checks the right to the file or program before the table.
    check_endpoint(cx, c)?;
    for need in &c.requires {
        perm::require(&cx.se, need)?;
    }
    match c.direction {
        CopyDirection::To => exec_copy_to(cx, c, plan, chan),
        CopyDirection::From => exec_copy_from(cx, c, chan),
    }
}

// ---------------------------------------------------------------------------------------------
// Options and shared helpers
// ---------------------------------------------------------------------------------------------

/// Flush the output buffer once it holds this many bytes.
const FLUSH_AT: usize = 64 * 1024;
/// Read size for file endpoints.
const FILE_CHUNK: usize = 64 * 1024;
/// Rows fetched per step when COPY TO a file reads a query.
const FETCH_BATCH: usize = 256;
/// Binary header: signature (11) + flags (4) + extension length (4).
const BIN_FIXED: usize = 19;
const BIN_SIGNATURE: &[u8; 11] = b"PGCOPY\n\xff\r\n\0";

/// Resolved options (bytes instead of chars).
struct Fmt<'a> {
    opts: &'a CopyOptions,
    format: CopyFormat,
    delim: u8,
    quote: u8,
    escape: u8,
    null: Cow<'a, [u8]>,
    default: Option<Cow<'a, [u8]>>,
    /// The null string as `COPY TO` writes it, in the encoding of the data (PG `null_print_client`).
    null_out: Cow<'a, [u8]>,
    /// Between the encoding of the data and the database's.
    codec: TextCodec,
}

impl<'a> Fmt<'a> {
    /// The encoding of the data when only clients can have it: the later bytes of its characters can look like
    /// a backslash, a quote or a delimiter (PG `encoding_embeds_ascii`).
    fn embeds_ascii(&self) -> Option<i32> {
        Some(self.codec.client).filter(|&client| client != self.codec.server && !is_server_encoding(client))
    }

    /// The bytes of the character at the start of `rest`, in data in the encoding `embeds`.
    fn character(embeds: Option<i32>, rest: &[u8]) -> Option<&[u8]> {
        let encoding = embeds.filter(|_| rest.first().is_some_and(|&b| b >= 0x80))?;
        let length = announced_length(encoding, rest).clamp(1, rest.len());
        rest.get(..length)
    }

    /// `session` is the codec of the client, whose encoding the data has unless ENCODING names another.
    fn new(opts: &'a CopyOptions, session: TextCodec) -> Result<Fmt<'a>> {
        let client = match &opts.encoding {
            Some(name) => encoding_id(name).ok_or_else(|| PgError::internal("unknown COPY encoding"))?,
            None => session.client,
        };
        let codec = TextCodec { client, server: session.server };
        Ok(Fmt {
            opts,
            format: opts.format,
            delim: one_byte(opts.delimiter, "delimiter")?,
            quote: one_byte(opts.quote, "quote")?,
            escape: one_byte(opts.escape, "escape")?,
            null: server_bytes(codec.server, &opts.null_string),
            default: opts.default_string.as_deref().map(|s| server_bytes(codec.server, s)),
            null_out: Cow::Borrowed(opts.null_string.as_bytes()),
            codec,
        })
    }

    /// Converted before any output, so that one the encoding lacks fails the whole `COPY TO`.
    fn for_output(mut self) -> Result<Fmt<'a>> {
        if self.format != CopyFormat::Binary {
            self.null_out = self.codec.encode(&self.opts.null_string)?.into_owned().into();
        }
        Ok(self)
    }

    fn force_null(&self, attnum: i16) -> bool {
        self.opts.force_null.contains(&attnum)
    }

    fn force_not_null(&self, attnum: i16) -> bool {
        self.opts.force_not_null.contains(&attnum)
    }

    fn force_quote(&self, attnum: i16) -> bool {
        self.opts.force_quote_all || self.opts.force_quote.contains(&attnum)
    }
}

fn one_byte(c: char, what: &str) -> Result<u8> {
    if c.is_ascii() {
        Ok(c as u8)
    } else {
        Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("COPY {what} must be a single one-byte character"),
        ))
    }
}

fn bad_format(message: impl Into<String>) -> PgError {
    PgError::new(SqlState(*b"22P04"), message)
}

/// Short input: wait for more data, or fail when the input has ended.
fn need_more(eof: bool) -> Result<Parse> {
    if eof {
        Err(bad_format("unexpected EOF in COPY data"))
    } else {
        Ok(None)
    }
}

/// The codec of the session's client.
fn session_codec(cx: &ExecContext) -> TextCodec {
    TextCodec { client: cx.se.io.client_encoding, server: cx.se.io_ctx().env.database_text().encoding }
}

/// The string that the bytes of a field stand for; for messages also when they are no valid text.
fn shown(fmt: &Fmt, bytes: &[u8]) -> String {
    server_text(fmt.codec.server, bytes).map_or_else(|_| String::from_utf8_lossy(bytes).into_owned(), Cow::into_owned)
}

/// Text escapes can produce any byte, so decoded fields are verified again (PG
/// `CopyReadAttributesText`). Such an error aborts COPY even under `ON_ERROR ignore`.
fn verify_fields(fmt: &Fmt, fields: &[RawField]) -> Result<()> {
    if fmt.format != CopyFormat::Text {
        return Ok(());
    }
    fields.iter().filter(|f| !f.null_candidate && !f.default_marker).try_for_each(|f| server_text(fmt.codec.server, &f.bytes).map(drop))
}

/// Column of a table by attnum; dropped or missing columns are an executor bug.
fn col_of(td: &TableDesc, attnum: i16) -> Result<&ColDesc> {
    match td.col(attnum) {
        Some(c) if !c.dropped => Ok(c),
        _ => Err(PgError::internal(format!("attnum {attnum} is not a live column of relation \"{}\"", td.name))),
    }
}

/// Server-side files need `pg_read_server_files` or `pg_write_server_files`, programs `pg_execute_server_program`.
fn require_server_role(cx: &ExecContext, role_name: &str, action: &str) -> Result<()> {
    let env = &cx.se.env;
    let snap = env.snapshot();
    let me = env.current_user();
    let graph = RoleGraph::build(snap, env.database())?;
    if graph.is_superuser(me) {
        return Ok(());
    }
    if let Some(role) = snap.role_by_name(role_name)
        && graph.has_privs_of_role(me, role.oid)? {
            return Ok(());
        }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to {action}"))
        .with_detail(format!("Only roles with privileges of the \"{role_name}\" role may {action}."))
        .with_hint("Anyone can COPY to stdout or from stdin. psql's \\copy command also works for anyone."))
}

/// Validate the endpoint against the direction and the current role.
fn check_endpoint(cx: &ExecContext, c: &BoundCopy) -> Result<()> {
    match (c.direction, &c.endpoint) {
        (CopyDirection::From, CopyEndpoint::Stdin) | (CopyDirection::To, CopyEndpoint::Stdout) => Ok(()),
        (CopyDirection::From, CopyEndpoint::Stdout) => {
            Err(PgError::new(SqlState::SYNTAX_ERROR, "syntax error at or near \"STDOUT\""))
        }
        (CopyDirection::To, CopyEndpoint::Stdin) => Err(PgError::new(SqlState::SYNTAX_ERROR, "syntax error at or near \"STDIN\"")),
        (_, CopyEndpoint::Program(_)) => {
            require_server_role(cx, "pg_execute_server_program", "COPY to or from an external program")?;
            Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "COPY with PROGRAM is not supported"))
        }
        (CopyDirection::From, CopyEndpoint::File(_)) => {
            require_server_role(cx, "pg_read_server_files", "COPY from a file")
        }
        (CopyDirection::To, CopyEndpoint::File(_)) => require_server_role(cx, "pg_write_server_files", "COPY to a file"),
    }
}

/// File channel for `COPY ... FROM/TO 'path'` (server side).
pub(crate) struct FileChannel {
    file: std::fs::File,
}

fn open_error(context: &str, e: &std::io::Error) -> PgError {
    if e.kind() == std::io::ErrorKind::NotFound {
        PgError::new(SqlState::UNDEFINED_FILE, format!("{context}: {e}"))
    } else {
        PgError::io(context, e)
    }
}

impl FileChannel {
    pub(crate) fn open(path: &str) -> Result<FileChannel> {
        match std::fs::File::open(path) {
            Ok(file) => Ok(FileChannel { file }),
            Err(e) => Err(open_error(&format!("could not open file \"{path}\" for reading"), &e)),
        }
    }

    fn create(path: &str, database: Option<&std::path::Path>) -> Result<FileChannel> {
        use crate::large_object::Created;
        match crate::large_object::create_unless_database(std::path::Path::new(path), database) {
            Ok(Created::File(file)) => Ok(FileChannel { file }),
            Ok(Created::IsDatabase) => Err(PgError::new(
                SqlState::OBJECT_IN_USE,
                format!("could not open file \"{path}\" for writing: it is the open database"),
            )),
            Ok(Created::Unidentified) => Err(crate::large_object::unidentified_file()),
            Err(e) => Err(open_error(&format!("could not open file \"{path}\" for writing"), &e)),
        }
    }
}

impl CopyChannel for FileChannel {
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        let mut buf = vec![0u8; FILE_CHUNK];
        match self.file.read(&mut buf) {
            Ok(0) => Ok(None),
            Ok(n) => {
                buf.truncate(n);
                Ok(Some(buf))
            }
            Err(e) => Err(PgError::io("could not read from file", &e)),
        }
    }

    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.file.write_all(data).map_err(|e| PgError::io("could not write to file", &e))
    }
}

// ---------------------------------------------------------------------------------------------
// Input records
// ---------------------------------------------------------------------------------------------

/// One input field after decoding.
struct RawField {
    /// Decoded bytes (text escapes resolved; CSV quotes removed).
    bytes: Vec<u8>,
    /// CSV: the field was quoted.
    quoted: bool,
    /// The raw field matched the null string (text: before unescaping; CSV: decoded, unquoted or quoted).
    null_candidate: bool,
    /// The raw unquoted field is the DEFAULT marker.
    default_marker: bool,
}

/// A parsed record: its fields, or the end-of-data marker.
enum Parsed {
    Row(Vec<RawField>),
    Eod,
}

/// Line terminator style (PG `EolType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Eol {
    Nl,
    Cr,
    CrLf,
}

/// Result of one parse attempt: the record, bytes consumed and the terminator (`None` = no terminator).
type Parse = Option<(Parsed, usize, Option<Eol>)>;

/// Buffered reader over the channel. Records are parsed from the buffered bytes; a parse that
/// needs more input returns `None` and the reader fetches another chunk, so a field or line may
/// span any number of chunks.
struct Reader {
    /// The binary field the last record error is about.
    bad_field: Option<usize>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    eol: Option<Eol>,
    /// The input is a client's COPY stream, not a server file.
    client: bool,
    /// Lines read so far, the current record included.
    line: u64,
    /// Bytes read from the input so far (`pg_stat_progress_copy.bytes_processed`).
    bytes_read: u64,
    /// Text of the current record without its terminator (text and CSV; for error contexts).
    record: Option<String>,
}

impl Reader {
    fn new(client: bool) -> Reader {
        Reader {
            bad_field: None, buf: Vec::new(), pos: 0, eof: false, eol: None, client, line: 0, bytes_read: 0, record: None }
    }

    fn fill(&mut self, chan: &mut dyn CopyChannel) -> Result<()> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        match chan.read_chunk()? {
            Some(data) => {
                self.bytes_read += data.len() as u64;
                self.buf.extend_from_slice(&data);
            }
            None => self.eof = true,
        }
        Ok(())
    }

    /// Next record (`None` = end of input).
    fn next_record(&mut self, chan: &mut dyn CopyChannel, fmt: &Fmt, ncols: usize) -> Result<Option<Parsed>> {
        self.line += 1;
        self.record = None;
        loop {
            let rest = &self.buf[self.pos..];
            let attempt = match fmt.format {
                CopyFormat::Text => parse_text(rest, self.eof, fmt, fmt.embeds_ascii())?,
                CopyFormat::Csv => match parse_csv(rest, self.eof, fmt, fmt.embeds_ascii()) {
                    Ok(attempt) => attempt,
                    Err(e) => {
                        self.record = Some(fmt.codec.decode(rest).map_or_else(|_| String::from_utf8_lossy(rest).into_owned(), Cow::into_owned));
                        return Err(e);
                    }
                },
                CopyFormat::Binary => parse_binary_row(rest, self.eof, ncols, &mut self.bad_field)?,
            };
            if let Some((mut parsed, used, term)) = attempt {
                if let Some(t) = term {
                    self.note_eol(t)?;
                }
                if matches!(parsed, Parsed::Eod) {
                    self.pos += used;
                    self.after_end_marker(chan, fmt.format == CopyFormat::Binary)?;
                    return Ok(Some(parsed));
                }
                if fmt.format != CopyFormat::Binary {
                    let ending = term.map_or(0, |t| if t == Eol::CrLf { 2 } else { 1 });
                    let raw = &self.buf[self.pos..self.pos + used - ending];
                    // Line breaks inside quoted CSV fields count as lines.
                    // The input itself must be valid before it is split into fields (PG converts it
                    // first, so the error carries no line data).
                    let text = fmt.codec.decode(raw)?;
                    let newline = if self.eol == Some(Eol::Cr) { b'\r' } else { b'\n' };
                    self.line += raw.iter().filter(|b| **b == newline).count() as u64;
                    let converted = server_bytes(fmt.codec.server, &text);
                    if *converted != *raw {
                        // Escapes in the fields stand for bytes of the database's encoding.
                        let again = match fmt.format {
                            CopyFormat::Csv => parse_csv(&converted, true, fmt, None)?,
                            _ => parse_text(&converted, true, fmt, None)?,
                        };
                        (parsed, ..) = again.ok_or_else(|| PgError::internal("converted COPY line is incomplete"))?;
                    }
                    // An empty line is one empty field, but the row of a table without columns.
                    if ncols == 0 && text.is_empty() {
                        parsed = Parsed::Row(Vec::new());
                    }
                    self.record = Some(text.into_owned());
                }
                self.pos += used;
                return Ok(Some(parsed));
            }
            if self.eof {
                return Ok(None);
            }
            self.fill(chan)?;
        }
    }

    /// The data ended with its own marker (a `\.` line, the binary trailer). A client's text is still
    /// read to the end of its COPY stream and ignored, so a CopyFail after the marker fails the COPY
    /// and no data is left for the command loop. Nothing may follow the binary trailer.
    fn after_end_marker(&mut self, chan: &mut dyn CopyChannel, binary: bool) -> Result<()> {
        if !binary && !self.client {
            return Ok(());
        }
        loop {
            if binary && self.pos < self.buf.len() {
                return Err(bad_format("received copy data after EOF marker"));
            }
            if self.eof {
                return Ok(());
            }
            self.pos = self.buf.len();
            self.fill(chan)?;
        }
    }

    /// The first terminator fixes the line style; later terminators must match it (PG rules).
    fn note_eol(&mut self, found: Eol) -> Result<()> {
        match self.eol {
            None => {
                self.eol = Some(found);
                Ok(())
            }
            Some(pref) if pref == found => Ok(()),
            Some(pref) => Err(eol_error(pref, found)),
        }
    }

    /// Binary file header (module docs). Consumes the 19 fixed bytes and the header extension.
    fn read_binary_header(&mut self, chan: &mut dyn CopyChannel) -> Result<()> {
        loop {
            let avail = &self.buf[self.pos..];
            if avail.len() >= BIN_FIXED {
                if avail[..11] != BIN_SIGNATURE[..] {
                    return Err(bad_format("COPY file signature not recognized"));
                }
                let flags = u32::from_be_bytes([avail[11], avail[12], avail[13], avail[14]]);
                if flags & (1 << 16) != 0 {
                    return Err(bad_format("invalid COPY file header (WITH OIDS)"));
                }
                if flags & 0xFFFF_0000 != 0 {
                    return Err(bad_format("unrecognized critical flags in COPY file header"));
                }
                let ext = i32::from_be_bytes([avail[15], avail[16], avail[17], avail[18]]);
                if ext < 0 {
                    return Err(bad_format("invalid COPY file header (wrong length)"));
                }
                let total = BIN_FIXED + ext as usize;
                if avail.len() >= total {
                    self.pos += total;
                    return Ok(());
                }
                if self.eof {
                    return Err(bad_format("invalid COPY file header (wrong length)"));
                }
            } else if self.eof {
                return Err(bad_format("COPY file signature not recognized"));
            }
            self.fill(chan)?;
        }
    }
}

fn eol_error(pref: Eol, found: Eol) -> PgError {
    let newline = || {
        PgError::new(SqlState(*b"22P04"), "literal newline found in data")
            .with_hint("Use \"\\n\" to represent newline.")
    };
    let carriage = || {
        PgError::new(SqlState(*b"22P04"), "literal carriage return found in data")
            .with_hint("Use \"\\r\" to represent carriage return.")
    };
    match found {
        Eol::Nl => newline(),
        Eol::Cr => carriage(),
        Eol::CrLf => {
            if pref == Eol::Cr {
                newline()
            } else {
                carriage()
            }
        }
    }
}

fn text_field(raw: &[u8], fmt: &Fmt) -> RawField {
    let default_marker = fmt.default.as_deref() == Some(raw);
    RawField { bytes: unescape_text(raw), quoted: false, null_candidate: *raw == *fmt.null, default_marker }
}

fn csv_field(bytes: Vec<u8>, quoted: bool, fmt: &Fmt) -> RawField {
    let null_candidate = *bytes == *fmt.null;
    let default_marker = !quoted && fmt.default.as_deref() == Some(bytes.as_slice());
    RawField { bytes, quoted, null_candidate, default_marker }
}

fn finish_text(mut fields: Vec<RawField>, raw: &[u8], used: usize, term: Option<Eol>, fmt: &Fmt) -> (Parsed, usize, Option<Eol>) {
    if fields.is_empty() && raw == &b"\\."[..] {
        return (Parsed::Eod, used, term);
    }
    fields.push(text_field(raw, fmt));
    (Parsed::Row(fields), used, term)
}

/// Text format record (module docs). `buf` starts at a record boundary.
fn parse_text(buf: &[u8], eof: bool, fmt: &Fmt, embeds: Option<i32>) -> Result<Parse> {
    let n = buf.len();
    let mut fields: Vec<RawField> = Vec::new();
    let mut raw: Vec<u8> = Vec::new();
    let mut i = 0usize;
    loop {
        if i >= n {
            if !eof || n == 0 {
                return Ok(None);
            }
            return Ok(Some(finish_text(fields, &raw, i, None, fmt)));
        }
        let c = buf[i];
        // A character cut short by the end of a chunk waits for the rest of it.
        if let Some(character) = Fmt::character(embeds, &buf[i..]) {
            if character.len() == n - i && !eof {
                return Ok(None);
            }
            raw.extend_from_slice(character);
            i += character.len();
            continue;
        }
        match c {
            b'\\' => {
                // `\.` ends the data, so it must be a line of its own (PG `CopyReadLineText`).
                if buf.get(i + 1) == Some(&b'.') {
                    let follows = buf.get(i + 2);
                    if follows.is_none() && !eof {
                        return Ok(None);
                    }
                    if i != 0 || follows.is_some_and(|c| !matches!(c, b'\n' | b'\r')) {
                        return Err(bad_format("end-of-copy marker is not alone on its line"));
                    }
                }
                if i + 1 >= n {
                    if !eof {
                        return Ok(None);
                    }
                    raw.push(c);
                    i += 1;
                } else if Fmt::character(embeds, &buf[i + 1..]).is_some() {
                    raw.push(c);
                    i += 1;
                } else {
                    raw.push(c);
                    raw.push(buf[i + 1]);
                    i += 2;
                }
            }
            b'\n' => return Ok(Some(finish_text(fields, &raw, i + 1, Some(Eol::Nl), fmt))),
            b'\r' => {
                if i + 1 >= n {
                    if !eof {
                        return Ok(None);
                    }
                    return Ok(Some(finish_text(fields, &raw, i + 1, Some(Eol::Cr), fmt)));
                }
                if buf[i + 1] == b'\n' {
                    return Ok(Some(finish_text(fields, &raw, i + 2, Some(Eol::CrLf), fmt)));
                }
                return Ok(Some(finish_text(fields, &raw, i + 1, Some(Eol::Cr), fmt)));
            }
            _ if c == fmt.delim => {
                fields.push(text_field(&raw, fmt));
                raw.clear();
                i += 1;
            }
            _ => {
                raw.push(c);
                i += 1;
            }
        }
    }
}

fn finish_csv(mut fields: Vec<RawField>, cur: Vec<u8>, quoted: bool, used: usize, term: Option<Eol>, fmt: &Fmt) -> (Parsed, usize, Option<Eol>) {
    fields.push(csv_field(cur, quoted, fmt));
    (Parsed::Row(fields), used, term)
}

/// CSV format record (module docs). Newlines inside quotes are data.
fn parse_csv(buf: &[u8], eof: bool, fmt: &Fmt, embeds: Option<i32>) -> Result<Parse> {
    let n = buf.len();
    let mut fields: Vec<RawField> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut quoted = false;
    let mut in_quote = false;
    let mut i = 0usize;
    loop {
        if i >= n {
            if !eof || n == 0 {
                return Ok(None);
            }
            if in_quote {
                return Err(bad_format("unterminated CSV quoted field"));
            }
            return Ok(Some(finish_csv(fields, cur, quoted, i, None, fmt)));
        }
        let c = buf[i];
        if let Some(character) = Fmt::character(embeds, &buf[i..]) {
            if character.len() == n - i && !eof {
                return Ok(None);
            }
            cur.extend_from_slice(character);
            i += character.len();
            continue;
        }
        if in_quote {
            if c == fmt.escape && fmt.escape != fmt.quote {
                if i + 1 >= n {
                    if !eof {
                        return Ok(None);
                    }
                    cur.push(c);
                    i += 1;
                } else if Fmt::character(embeds, &buf[i + 1..]).is_some() {
                    cur.push(c);
                    i += 1;
                } else {
                    let d = buf[i + 1];
                    if d == fmt.quote || d == fmt.escape {
                        cur.push(d);
                    } else {
                        cur.push(c);
                        cur.push(d);
                    }
                    i += 2;
                }
            } else if c == fmt.quote {
                if i + 1 >= n && !eof {
                    return Ok(None);
                }
                if i + 1 < n && buf[i + 1] == fmt.quote {
                    cur.push(c);
                    i += 2;
                } else {
                    in_quote = false;
                    i += 1;
                }
            } else {
                cur.push(c);
                i += 1;
            }
            continue;
        }
        if c == fmt.quote {
            in_quote = true;
            quoted = true;
            i += 1;
            continue;
        }
        if c == fmt.delim {
            fields.push(csv_field(std::mem::take(&mut cur), quoted, fmt));
            quoted = false;
            i += 1;
            continue;
        }
        match c {
            b'\n' => return Ok(Some(finish_csv(fields, cur, quoted, i + 1, Some(Eol::Nl), fmt))),
            b'\r' => {
                if i + 1 >= n {
                    if !eof {
                        return Ok(None);
                    }
                    return Ok(Some(finish_csv(fields, cur, quoted, i + 1, Some(Eol::Cr), fmt)));
                }
                if buf[i + 1] == b'\n' {
                    return Ok(Some(finish_csv(fields, cur, quoted, i + 2, Some(Eol::CrLf), fmt)));
                }
                return Ok(Some(finish_csv(fields, cur, quoted, i + 1, Some(Eol::Cr), fmt)));
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
}

/// Binary tuple: field count, then length-prefixed fields. `-1` count is the trailer; input without one
/// simply ends.
/// `bad_field` is set to the field that an error is about, for the error's context.
fn parse_binary_row(buf: &[u8], eof: bool, ncols: usize, bad_field: &mut Option<usize>) -> Result<Parse> {
    // Too short for a field count: more input is needed, or the input ends here.
    if buf.len() < 2 {
        return Ok(None);
    }
    let cnt = i16::from_be_bytes([buf[0], buf[1]]);
    if cnt == -1 {
        return Ok(Some((Parsed::Eod, 2, None)));
    }
    if cnt < 0 || cnt as usize != ncols {
        return Err(bad_format(format!("row field count is {cnt}, expected {ncols}")));
    }
    let mut pos = 2usize;
    let mut fields = Vec::with_capacity(ncols);
    for field in 0..ncols {
        if buf.len() < pos + 4 {
            return need_more(eof).inspect_err(|_| *bad_field = Some(field));
        }
        let len = i32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
        pos += 4;
        if len == -1 {
            fields.push(RawField { bytes: Vec::new(), quoted: false, null_candidate: true, default_marker: false });
            continue;
        }
        if len < 0 {
            *bad_field = Some(field);
            return Err(bad_format("invalid field size"));
        }
        let len = len as usize;
        if buf.len() < pos + len {
            return need_more(eof).inspect_err(|_| *bad_field = Some(field));
        }
        fields.push(RawField { bytes: buf[pos..pos + len].to_vec(), quoted: false, null_candidate: false, default_marker: false });
        pos += len;
    }
    Ok(Some((Parsed::Row(fields), pos, None)))
}

/// Text input escapes (module docs): `\b \f \n \r \t \v`, octal `\ooo`, hex `\xhh`, else the char.
fn unescape_text(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let c = raw[i];
        if c != b'\\' || i + 1 >= raw.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let d = raw[i + 1];
        i += 2;
        match d {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(11),
            b'x' => {
                let mut v: u32 = 0;
                let mut k = 0;
                while k < 2 && i < raw.len() {
                    match hex_value(raw[i]) {
                        Some(h) => {
                            v = v * 16 + h;
                            i += 1;
                            k += 1;
                        }
                        None => break,
                    }
                }
                if k == 0 {
                    out.push(b'x');
                } else {
                    out.push(v as u8);
                }
            }
            b'0'..=b'7' => {
                let mut v: u32 = (d - b'0') as u32;
                let mut k = 1;
                while k < 3 && i < raw.len() && (b'0'..=b'7').contains(&raw[i]) {
                    v = v * 8 + (raw[i] - b'0') as u32;
                    i += 1;
                    k += 1;
                }
                out.push(v as u8);
            }
            other => out.push(other),
        }
    }
    out
}

fn hex_value(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as u32),
        b'a'..=b'f' => Some((c - b'a' + 10) as u32),
        b'A'..=b'F' => Some((c - b'A' + 10) as u32),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Output formatting
// ---------------------------------------------------------------------------------------------

/// One output column: the row slot it reads, its type and CSV force-quote flag.
struct OutCol {
    idx: usize,
    ty: TypeId,
    force_quote: bool,
}

/// Text output escapes (PG `CopyAttributeOutText`): delimiter gets a backslash, backslash doubles,
/// `\b \f \n \r \t \v` become letters.
fn escape_text_into(out: &mut Vec<u8>, bytes: &[u8], fmt: &Fmt) {
    let mut at = 0;
    while let Some(&c) = bytes.get(at) {
        if let Some(character) = Fmt::character(fmt.embeds_ascii(), &bytes[at..]) {
            out.extend_from_slice(character);
            at += character.len();
            continue;
        }
        at += 1;
        let letter = match c {
            8 => Some(b'b'),
            12 => Some(b'f'),
            b'\n' => Some(b'n'),
            b'\r' => Some(b'r'),
            b'\t' => Some(b't'),
            11 => Some(b'v'),
            _ => None,
        };
        if let Some(l) = letter {
            out.push(b'\\');
            out.push(l);
        } else if c == b'\\' || c == fmt.delim {
            out.push(b'\\');
            out.push(c);
        } else {
            out.push(c);
        }
    }
}

/// CSV output (PG `CopyAttributeOutCSV`): quote when forced, equal to the null string, containing
/// the delimiter, quote, newline or carriage return, or a lone `\.` (single column).
fn csv_field_into(out: &mut Vec<u8>, bytes: &[u8], force: bool, single: bool, fmt: &Fmt) {
    let embeds = fmt.embeds_ascii();
    let special = |c: u8| c == fmt.delim || c == fmt.quote || c == b'\n' || c == b'\r';
    let mut at = 0;
    let mut found = false;
    while let Some(&c) = bytes.get(at) {
        found |= special(c);
        at += Fmt::character(embeds, &bytes[at..]).map_or(1, <[u8]>::len);
    }
    let needs_quote = force || bytes == &*fmt.null_out || (single && bytes == &b"\\."[..]) || found;
    if needs_quote {
        out.push(fmt.quote);
        let mut at = 0;
        while let Some(&c) = bytes.get(at) {
            if let Some(character) = Fmt::character(embeds, &bytes[at..]) {
                out.extend_from_slice(character);
                at += character.len();
                continue;
            }
            if c == fmt.quote || c == fmt.escape {
                out.push(fmt.escape);
            }
            out.push(c);
            at += 1;
        }
        out.push(fmt.quote);
    } else {
        out.extend_from_slice(bytes);
    }
}

fn write_header(buf: &mut Vec<u8>, fmt: &Fmt, names: &[String]) -> Result<()> {
    if fmt.format == CopyFormat::Binary {
        buf.extend_from_slice(BIN_SIGNATURE);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        return Ok(());
    }
    if !fmt.opts.header {
        return Ok(());
    }
    let single = names.len() == 1;
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            buf.push(fmt.delim);
        }
        if fmt.format == CopyFormat::Csv {
            csv_field_into(buf, &fmt.codec.encode(name)?, false, single, fmt);
        } else {
            escape_text_into(buf, &fmt.codec.encode(name)?, fmt);
        }
    }
    buf.push(b'\n');
    Ok(())
}

fn write_trailer(buf: &mut Vec<u8>, fmt: &Fmt) {
    if fmt.format == CopyFormat::Binary {
        buf.extend_from_slice(&(-1i16).to_be_bytes());
    }
}

/// One row out (module docs). `row` holds the full row; `cols` select the slots.
fn format_row(ctx: &IoCtx<'_>, fmt: &Fmt, cols: &[OutCol], row: &[Datum], out: &mut Vec<u8>) -> Result<()> {
    if fmt.format == CopyFormat::Binary {
        out.extend_from_slice(&(cols.len() as i16).to_be_bytes());
        for col in cols {
            let v = row.get(col.idx).ok_or_else(|| PgError::internal("COPY output row is too short"))?;
            if v.is_null() {
                out.extend_from_slice(&(-1i32).to_be_bytes());
                continue;
            }
            let bytes = io::send(ctx, col.ty, v)?;
            let len = i32::try_from(bytes.len()).map_err(|_| PgError::new(SqlState(*b"54000"), "COPY field is too large"))?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&bytes);
        }
        return Ok(());
    }
    let csv = fmt.format == CopyFormat::Csv;
    for (i, col) in cols.iter().enumerate() {
        if i > 0 {
            out.push(fmt.delim);
        }
        let v = row.get(col.idx).ok_or_else(|| PgError::internal("COPY output row is too short"))?;
        if v.is_null() {
            out.extend_from_slice(&fmt.null_out);
            continue;
        }
        let text = io::output(ctx, col.ty, v)?;
        let bytes = fmt.codec.encode(&text)?;
        if csv {
            csv_field_into(out, &bytes, col.force_quote, cols.len() == 1, fmt);
        } else {
            escape_text_into(out, &bytes, fmt);
        }
    }
    out.push(b'\n');
    Ok(())
}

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

fn exec_copy_to(cx: &mut ExecContext, c: &BoundCopy, plan: Option<&Plan>, chan: &mut dyn CopyChannel) -> Result<ExecResult> {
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

/// Rewrite `COPY FROM WHERE`: user cols -> `InputRef`, `tableoid`/`ctid` -> const, keep other system cols.
fn prepare_copy_where(expr: BoundExpr, table_oid: Oid) -> Result<BoundExpr> {
    expr.transform(&mut |n: BoundExpr| match n.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum >= 1 => Ok(BoundExpr::input_ref((c.attnum - 1) as u32, n.ty)),
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum == TABLEOID_ATTNUM => Ok(BoundExpr::new(ExprKind::Const(Datum::Oid(table_oid)), TypeId::OID)),
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum == -1 => Ok(BoundExpr::new(ExprKind::Const(Datum::Int8(((u32::MAX as u64) << 16) as i64)), TypeId::TID)),
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum < 0 => Ok(BoundExpr { kind: ExprKind::Column(c), ty: n.ty, collation: n.collation }),
        ExprKind::Column(_) => Err(PgError::internal("could not bind stored expression: unexpected column reference")),
        ExprKind::OuterRef(_) | ExprKind::SubLink(_) | ExprKind::SubPlan(_) => Err(PgError::internal("could not bind stored expression: unexpected sub-query or outer reference")),
        kind => Ok(BoundExpr { kind, ty: n.ty, collation: n.collation }),
    })
}

fn exec_copy_from(cx: &mut ExecContext, c: &BoundCopy, chan: &mut dyn CopyChannel) -> Result<ExecResult> {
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
fn field_is_null(fmt: &Fmt, attnum: i16, f: &RawField) -> bool {
    f.null_candidate && if f.quoted { fmt.force_null(attnum) } else { !fmt.force_not_null(attnum) }
}

/// Datum of one non-NULL input field, through the type's input or receive function.
fn field_datum(ctx: &IoCtx<'_>, fmt: &Fmt, ty: TypeId, f: &RawField) -> Result<Datum> {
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
fn is_soft_input_error(e: &PgError) -> bool {
    matches!(e.sqlstate.class(), "22" | "23" | "42") || matches!(&e.sqlstate.0, b"54000" | b"3F000")
}

/// Values in error contexts are cut like PG's `limit_printout_length`.
const MAX_COPY_DATA_DISPLAY: usize = 100;

fn printable(text: &str) -> String {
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
struct Place {
    line: u64,
    record: Option<String>,
    column: Option<(String, Option<String>)>,
    /// Queued notices that already have their context.
    noted: usize,
}

impl Place {
    fn describe(&self, relation: &str, binary: bool) -> String {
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
    fn note_notices(&mut self, se: &SessionEnv<'_>, relation: &str, binary: bool) {
        let mut queue = se.notices.borrow_mut();
        for notice in queue.iter_mut().skip(self.noted) {
            *notice = notice.clone().with_context_line(self.describe(relation, binary));
        }
        self.noted = queue.len();
    }
}

/// `HEADER MATCH`: the header fields must be the names of the copied columns.
fn check_header(td: &TableDesc, attnums: &[i16], fmt: &Fmt, fields: &[RawField]) -> Result<()> {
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

/// What turns the fields of one record into values: of COPY FROM, and of a file_fdw scan.
struct InputColumns<'a> {
    td: &'a TableDesc,
    attnums: &'a [i16],
    /// Default expressions of the copied columns, for the DEFAULT marker.
    marker_defaults: &'a [Option<BoundExpr>],
    fmt: &'a Fmt<'a>,
}

impl InputColumns<'_> {
    /// Values of the copied columns; `None` when `ON_ERROR ignore` skips the row.
    fn values(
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
struct CopyFrom<'a> {
    td: &'a TableDesc,
    attnums: &'a [i16],
    spec: &'a InsertSpec,
    /// Default expressions of the copied columns, for the DEFAULT marker.
    marker_defaults: Vec<Option<BoundExpr>>,
    where_expr: Option<&'a BoundExpr>,
    fmt: &'a Fmt<'a>,
    /// Rows skipped by `ON_ERROR ignore`.
    skipped: u64,
    /// Rows left out by the `WHERE` clause.
    excluded: u64,
    /// The progress entry this COPY publishes (`pg_stat_progress_copy`), without the counts.
    progress: pgarbor_core::session::CopyProgress,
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
        crate::triggers::has_row_before(cx, self.td.oid, pgarbor_catalog::model::TriggerEvent::Insert)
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
        if let Some(w) = self.where_expr
            && !eval::eval_qual(ex, w, &row)? {
                self.excluded += 1;
                return Ok(false);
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

    fn run(&mut self, cx: &mut ExecContext, input: &mut dyn CopyChannel, client: bool) -> Result<u64> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// In SJIS the second byte of a character can be a backslash (PostgreSQL 18.7 converts before it splits).
    #[test]
    fn a_backslash_inside_a_character_is_not_one() {
        let o = CopyOptions { encoding: Some("sjis".into()), ..opts(CopyFormat::Text) };
        let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
        let line = b"\x95\x5c\t\x95\x5c\n";
        let Ok(Some((Parsed::Row(fields), used, _))) = parse_text(line, true, &fmt, fmt.embeds_ascii()) else {
            panic!("no row")
        };
        assert_eq!((fields.len(), used), (2, line.len()));
        let mut out = Vec::new();
        escape_text_into(&mut out, b"\x95\x5c\\", &fmt);
        assert_eq!(out, b"\x95\x5c\\\\");
    }

    #[test]
    fn end_marker_must_be_alone_on_its_line() {
        let o = opts(CopyFormat::Text);
        let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
        for bad in [&b"\\.junk\n"[..], b"1\\.\n"] {
            let e = parse_text(bad, true, &fmt, None).map(|_| ()).unwrap_err();
            assert_eq!(e.message, "end-of-copy marker is not alone on its line");
        }
        assert!(matches!(parse_text(b"\\.\n", true, &fmt, None), Ok(Some((Parsed::Eod, 3, _)))));
        assert!(matches!(parse_text(b"a\\\\.\n", true, &fmt, None), Ok(Some((Parsed::Row(_), _, _)))));
    }

    /// Channel that hands out its input in fixed-size pieces (chunk-boundary tests).
    struct Chunks {
        pieces: VecDeque<Vec<u8>>,
        out: Vec<u8>,
    }

    impl Chunks {
        fn split(data: &[u8], size: usize) -> Chunks {
            Chunks { pieces: data.chunks(size).map(|c| c.to_vec()).collect(), out: Vec::new() }
        }
    }

    impl CopyChannel for Chunks {
        fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
            Ok(self.pieces.pop_front())
        }
        fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
            self.out.extend_from_slice(data);
            Ok(())
        }
    }

    fn opts(format: CopyFormat) -> CopyOptions {
        let (delim, null, quote) = match format {
            CopyFormat::Csv => (',', String::new(), '"'),
            _ => ('\t', "\\N".to_string(), '"'),
        };
        CopyOptions {
            format,
            delimiter: delim,
            null_string: null,
            header: false,
            quote,
            escape: quote,
            force_quote_all: false,
            convert_selectively: None,
            force_quote: Vec::new(),
            force_not_null: Vec::new(),
            force_null: Vec::new(),
            encoding: None,
            freeze: false,
            default_string: None,
            header_match: false,
            on_error_ignore: false,
            log_verbosity: CopyLogVerbosity::Default,
            reject_limit: None,
        }
    }

    /// All records of `data` read through `chan` (chunked), as decoded field bytes (`None` = NULL).
    fn read_all(data: &[u8], chunk: usize, o: &CopyOptions, ncols: usize) -> Result<Vec<Vec<Option<Vec<u8>>>>> {
        let fmt = Fmt::new(o, TextCodec::default())?;
        let mut chan = Chunks::split(data, chunk);
        let mut reader = Reader::new(true);
        if fmt.format == CopyFormat::Binary {
            reader.read_binary_header(&mut chan)?;
        }
        let mut rows = Vec::new();
        while let Some(p) = reader.next_record(&mut chan, &fmt, ncols)? {
            match p {
                Parsed::Eod => break,
                Parsed::Row(fields) => rows.push(
                    fields
                        .into_iter()
                        .map(|f| if f.null_candidate && !f.quoted { None } else { Some(f.bytes) })
                        .collect(),
                ),
            }
        }
        Ok(rows)
    }

    fn s(v: &str) -> Option<Vec<u8>> {
        Some(v.as_bytes().to_vec())
    }

    /// PostgreSQL 18.6: every empty line is a row of a table without columns.
    #[test]
    fn a_table_without_columns_takes_empty_lines() {
        for format in [CopyFormat::Text, CopyFormat::Csv] {
            let o = opts(format);
            assert_eq!(read_all(b"\n\n", 1, &o, 0).expect("rows"), vec![Vec::new(), Vec::new()]);
            assert_eq!(read_all(b"\n", 1, &o, 1).expect("rows").first().map(Vec::len), Some(1));
            assert_eq!(read_all(b"a\n", 1, &o, 0).expect("rows").first().map(Vec::len), Some(1));
        }
    }

    #[test]
    fn unescape_text_rules() {
        assert_eq!(unescape_text(b"a\\tb"), b"a\tb".to_vec());
        assert_eq!(unescape_text(b"\\b\\f\\n\\r\\v"), vec![8, 12, b'\n', b'\r', 11]);
        assert_eq!(unescape_text(b"\\x41\\x4"), b"A\x04".to_vec());
        assert_eq!(unescape_text(b"\\xg"), b"xg".to_vec());
        assert_eq!(unescape_text(b"\\101\\0"), b"A\0".to_vec());
        assert_eq!(unescape_text(b"\\\\\\q"), b"\\q".to_vec());
        assert_eq!(unescape_text(b"abc\\"), b"abc\\".to_vec());
    }

    #[test]
    fn text_output_escapes() {
        let o = opts(CopyFormat::Text);
        let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
        let mut out = Vec::new();
        escape_text_into(&mut out, b"a\tb\\c\nd", &fmt);
        assert_eq!(out, b"a\\tb\\\\c\\nd".to_vec());
        let mut out = Vec::new();
        escape_text_into(&mut out, b"x,y", &fmt);
        assert_eq!(out, b"x,y".to_vec());
    }

    #[test]
    fn text_round_trip_null_and_columns() {
        let o = opts(CopyFormat::Text);
        let rows = read_all(b"1\tfoo\n2\t\\N\n", 1000, &o, 2).unwrap();
        assert_eq!(rows, vec![vec![s("1"), s("foo")], vec![s("2"), None]]);
    }

    #[test]
    fn text_chunk_boundaries_do_not_change_result() {
        let o = opts(CopyFormat::Text);
        let data = b"ab\\\ncd\t\\N\nlast\tx\\\ty\n";
        let whole = read_all(data, data.len(), &o, 2).unwrap();
        for size in 1..=data.len() {
            assert_eq!(read_all(data, size, &o, 2).unwrap(), whole, "chunk size {size}");
        }
        assert_eq!(whole.len(), 2);
    }

    #[test]
    fn text_end_marker_stops_input() {
        let o = opts(CopyFormat::Text);
        let rows = read_all(b"a\nb\n\\.\nignored\n", 3, &o, 1).unwrap();
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
    }

    #[test]
    fn literal_carriage_return_is_rejected() {
        let o = opts(CopyFormat::Text);
        let err = read_all(b"a\nb\rc\n", 100, &o, 1).unwrap_err();
        assert_eq!(err.message, "literal carriage return found in data");
        let err = read_all(b"a\r\nb\n", 100, &o, 1).unwrap_err();
        assert_eq!(err.message, "literal newline found in data");
    }

    #[test]
    fn end_marker_is_data_in_csv() {
        let o = opts(CopyFormat::Csv);
        let rows = read_all(b"a\n\\.\nb\n", 3, &o, 1).unwrap();
        assert_eq!(rows, vec![vec![s("a")], vec![s("\\.")], vec![s("b")]]);
    }

    #[test]
    fn csv_quotes_and_embedded_newlines() {
        let o = opts(CopyFormat::Csv);
        let rows = read_all(b"\"a,b\",\"c\"\"d\"\n\"multi\nline\",\n", 2, &o, 2).unwrap();
        assert_eq!(rows, vec![vec![s("a,b"), s("c\"d")], vec![s("multi\nline"), None]]);
    }

    #[test]
    fn csv_quoted_null_is_not_null() {
        let o = opts(CopyFormat::Csv);
        let rows = read_all(b"\"\",x\n", 100, &o, 2).unwrap();
        assert_eq!(rows, vec![vec![s(""), s("x")]]);
    }

    #[test]
    fn csv_output_quoting_round_trip() {
        let o = opts(CopyFormat::Csv);
        let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
        let mut out = Vec::new();
        csv_field_into(&mut out, b"a,b\nc\"d", false, false, &fmt);
        assert_eq!(out, b"\"a,b\nc\"\"d\"".to_vec());
        let mut out = Vec::new();
        csv_field_into(&mut out, b"", false, false, &fmt);
        assert_eq!(out, b"\"\"".to_vec());
        let mut out = Vec::new();
        csv_field_into(&mut out, b"plain", false, false, &fmt);
        assert_eq!(out, b"plain".to_vec());
        let mut out = Vec::new();
        csv_field_into(&mut out, b"\\.", false, true, &fmt);
        assert_eq!(out, b"\"\\.\"".to_vec());
    }

    #[test]
    fn binary_round_trip_layout() {
        let o = opts(CopyFormat::Binary);
        let mut data = Vec::new();
        data.extend_from_slice(BIN_SIGNATURE);
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&2i16.to_be_bytes());
        data.extend_from_slice(&4i32.to_be_bytes());
        data.extend_from_slice(&7i32.to_be_bytes());
        data.extend_from_slice(&(-1i32).to_be_bytes());
        data.extend_from_slice(&(-1i16).to_be_bytes());
        let rows = read_all(&data, 5, &o, 2).unwrap();
        assert_eq!(rows, vec![vec![Some(7i32.to_be_bytes().to_vec()), None]]);
    }

    #[test]
    fn binary_bad_signature_is_22p04() {
        let o = opts(CopyFormat::Binary);
        let err = read_all(b"NOTPGCOPY-------------", 100, &o, 1).unwrap_err();
        assert_eq!(err.message, "COPY file signature not recognized");
    }

    #[test]
    fn binary_field_count_mismatch() {
        let o = opts(CopyFormat::Binary);
        let mut data = Vec::new();
        data.extend_from_slice(BIN_SIGNATURE);
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&3i16.to_be_bytes());
        let err = read_all(&data, 100, &o, 2).unwrap_err();
        assert_eq!(err.message, "row field count is 3, expected 2");
    }

    #[test]
    fn copy_from_where_tableoid_filters_rows() -> Result<()> {
        use std::cell::Cell;
        use pgarbor_catalog::builtin::PUBLIC_NAMESPACE;
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::Persistence;
        use pgarbor_catalog::testing;
        use pgarbor_sql::binder::context::{BindContext, BindSession};
        use pgarbor_sql::ir::BoundStatement;
        use pgarbor_types::context::IoConfig;

        use crate::context::{NoGuc, NoServices};
        use crate::memtxn::MemTxn;

        let (mut kv, env) = testing::bootstrapped()?;
        let mut table_oid: Oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let spec = CreateTableSpec {
                namespace: PUBLIC_NAMESPACE,
                name: "t_copy_oid".to_string(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            };
            table_oid = t
                .create_table(&spec)?
                .ok_or_else(|| PgError::internal("create_table returned no table"))?
                .table;
            Ok(())
        })?;

        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let mut txn = MemTxn::new();

        let run_copy = |txn: &mut MemTxn, sql: &str, data: &[u8]| -> Result<ExecResult> {
            let raw = pgarbor_sql::parse(sql)?;
            let ctx = BindContext {
                env: &env,
                session: BindSession { database: "postgres".to_string() },
                io_config: IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::binder::bind(&raw[0], &ctx)?;
            let BoundStatement::Copy(c) = bound.statement else {
                panic!("expected BoundStatement::Copy");
            };
            let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
            let mut cx = ExecContext::new(txn, se);
            let mut chan = Chunks::split(data, 1024);
            exec_copy_from(&mut cx, &c, &mut chan)
        };

        // Matching tableoid inserts both rows.
        let eq_sql = format!("COPY t_copy_oid FROM STDIN WHERE tableoid = {table_oid}");
        let res = run_copy(&mut txn, &eq_sql, b"1\n2\n\\.\n")?;
        assert_eq!(res.tag(), "COPY 2");

        // Non-matching tableoid filters out all rows.
        let ne_sql = format!("COPY t_copy_oid FROM STDIN WHERE tableoid <> {table_oid}");
        let res = run_copy(&mut txn, &ne_sql, b"3\n4\n\\.\n")?;
        assert_eq!(res.tag(), "COPY 0");

        // Nested expression containing tableoid (COALESCE + AND) filters properly.
        let nested_sql = format!("COPY t_copy_oid FROM STDIN WHERE COALESCE(tableoid, 0) = {table_oid} AND a > 10");
        let res = run_copy(&mut txn, &nested_sql, b"5\n15\n25\n\\.\n")?;
        assert_eq!(res.tag(), "COPY 2");

        Ok(())
    }
}
