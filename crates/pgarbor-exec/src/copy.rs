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
use std::borrow::Cow;
use std::io::{Read, Write};

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_plan::plan::Plan;
use pgarbor_sql::ir::{BoundCopy, CopyDirection, CopyEndpoint, CopyFormat, CopyOptions};
use pgarbor_types::text::encoding::{
    announced_length, encoding_id, is_server_encoding, server_bytes, server_text, TextCodec,
};

use crate::context::{reaches_client, ExecContext, SessionEnv};
use crate::perm;
use crate::result::ExecResult;
use crate::tabledesc::{ColDesc, TableDesc};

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
                    self.line += raw.iter().fold(0u64, |n, &b| n + u64::from(b == newline));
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

#[path = "copy_parse.rs"]
mod parse;
#[path = "copy_exec.rs"]
mod exec;
#[path = "copy_from.rs"]
mod from;

use self::exec::{exec_copy_from, exec_copy_to};
pub(crate) use self::exec::{plan_defaults, CopyRows};
use self::parse::{eol_error, parse_binary_row, parse_csv, parse_text};

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
