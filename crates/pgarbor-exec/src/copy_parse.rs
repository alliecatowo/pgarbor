//! Record parsing and text/CSV/binary formatting for `COPY`.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::CopyFormat;
use pgarbor_types::context::IoCtx;
use pgarbor_types::io;
use pgarbor_types::{Datum, TypeId};

use super::{bad_format, need_more, Eol, Fmt, Parse, Parsed, RawField, BIN_SIGNATURE};

pub(super) fn eol_error(pref: Eol, found: Eol) -> PgError {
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

pub(super) fn csv_field(bytes: Vec<u8>, quoted: bool, fmt: &Fmt) -> RawField {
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
pub(super) fn parse_text(buf: &[u8], eof: bool, fmt: &Fmt, embeds: Option<i32>) -> Result<Parse> {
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
pub(super) fn parse_csv(buf: &[u8], eof: bool, fmt: &Fmt, embeds: Option<i32>) -> Result<Parse> {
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
pub(super) fn parse_binary_row(buf: &[u8], eof: bool, ncols: usize, bad_field: &mut Option<usize>) -> Result<Parse> {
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
pub(super) fn unescape_text(raw: &[u8]) -> Vec<u8> {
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
pub(super) struct OutCol {
    pub(super) idx: usize,
    pub(super) ty: TypeId,
    pub(super) force_quote: bool,
}

/// Text output escapes (PG `CopyAttributeOutText`): delimiter gets a backslash, backslash doubles,
/// `\b \f \n \r \t \v` become letters.
pub(super) fn escape_text_into(out: &mut Vec<u8>, bytes: &[u8], fmt: &Fmt) {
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
pub(super) fn csv_field_into(out: &mut Vec<u8>, bytes: &[u8], force: bool, single: bool, fmt: &Fmt) {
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

pub(super) fn write_header(buf: &mut Vec<u8>, fmt: &Fmt, names: &[String]) -> Result<()> {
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

pub(super) fn write_trailer(buf: &mut Vec<u8>, fmt: &Fmt) {
    if fmt.format == CopyFormat::Binary {
        buf.extend_from_slice(&(-1i16).to_be_bytes());
    }
}

/// One row out (module docs). `row` holds the full row; `cols` select the slots.
pub(super) fn format_row(ctx: &IoCtx<'_>, fmt: &Fmt, cols: &[OutCol], row: &[Datum], out: &mut Vec<u8>) -> Result<()> {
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
