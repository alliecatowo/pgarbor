//! The xml type and SQL/XML value functions (PG `utils/adt/xml.c`).
//!
//! An xml value is its text (`Datum::Text`): input only checks well-formedness, so the text is kept
//! as written. [`output`] drops a redundant XML declaration like `xml_out` does.
pub(crate) mod funcs;
pub mod mapping;
pub mod parser;
pub mod serialize;
pub mod xpath;
pub use funcs::{table, TableValue};

use crate::context::{DateStyle, IoConfig, IoCtx};
use crate::datum::{DATE_INFINITY, DATE_NEG_INFINITY, TIMESTAMP_INFINITY, TIMESTAMP_NEG_INFINITY};
use crate::system_funcs::encoding_id;
use crate::text::encoding::{from_client, name_of, SQL_ASCII, UTF8};
use crate::{oids, registry};
use crate::datum::{Datum, TypeId};
use parser::{Doc, Kind, Options};
use pgarbor_common::{PgError, Result, SqlState};

pub const INVALID_DOCUMENT: SqlState = SqlState(*b"2200M");
pub const INVALID_CONTENT: SqlState = SqlState(*b"2200N");

/// The XML declaration at the start of a value.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decl {
    pub version: Option<String>,
    /// `standalone` when written.
    pub standalone: Option<bool>,
    /// `encoding` as written (its name, not yet an encoding id).
    pub encoding: Option<String>,
    /// Bytes the declaration occupies (0 when there is none).
    pub len: usize,
}

/// PG `parse_xml_decl`: `Err` carries the error detail.
pub fn parse_decl(s: &str) -> std::result::Result<Decl, &'static str> {
    let Some(mut rest) = s.strip_prefix("<?xml") else {
        return Ok(Decl::default());
    };
    if rest.chars().next().is_some_and(|c| parser::is_name_char(c) || c == ':') {
        return Ok(Decl::default());
    }
    const SPACE: &str = "Space required.";
    const UNFINISHED: &str = "Parsing XML declaration: '?>' expected.";
    fn blanks(rest: &mut &str) -> bool {
        let trimmed = rest.trim_start_matches([' ', '\t', '\n', '\r']);
        let skipped = trimmed.len() != rest.len();
        *rest = trimmed;
        skipped
    }
    fn value<'a>(rest: &mut &'a str) -> std::result::Result<&'a str, &'static str> {
        blanks(rest);
        *rest = rest.strip_prefix('=').ok_or("Invalid character value.")?;
        blanks(rest);
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\'')).ok_or("Invalid character value.")?;
        let body = &rest[1..];
        let end = body.find(quote).ok_or("Invalid character value.")?;
        *rest = &body[end + 1..];
        Ok(&body[..end])
    }
    let mut decl = Decl::default();
    if !blanks(&mut rest) {
        return Err(SPACE);
    }
    rest = rest.strip_prefix("version").ok_or("Malformed declaration: missing version.")?;
    decl.version = Some(value(&mut rest)?.to_string());
    let mut blank = blanks(&mut rest);
    if let Some(after) = rest.strip_prefix("encoding") {
        if !blank {
            return Err(SPACE);
        }
        rest = after;
        decl.encoding = Some(value(&mut rest)?.to_string());
        blank = blanks(&mut rest);
    }
    if let Some(after) = rest.strip_prefix("standalone") {
        if !blank {
            return Err(SPACE);
        }
        rest = after;
        decl.standalone = Some(match value(&mut rest)? {
            "yes" => true,
            "no" => false,
            _ => return Err("standalone accepts only 'yes' or 'no'."),
        });
        blanks(&mut rest);
    }
    rest = rest.strip_prefix("?>").ok_or(UNFINISHED)?;
    decl.len = s.len() - rest.len();
    Ok(decl)
}

/// PG `print_xml_decl`: writes a declaration unless every part of it is the default. `encoding` names one other than
/// UTF8 that the value is sent in.
fn print_decl(out: &mut String, version: Option<&str>, encoding: Option<&str>, standalone: Option<bool>) -> bool {
    if version.is_none_or(|v| v == "1.0") && encoding.is_none() && standalone.is_none() {
        return false;
    }
    out.push_str("<?xml version=\"");
    out.push_str(version.unwrap_or("1.0"));
    out.push('"');
    if let Some(encoding) = encoding {
        out.push_str(" encoding=\"");
        out.push_str(encoding);
        out.push('"');
    }
    match standalone {
        Some(true) => out.push_str(" standalone=\"yes\""),
        Some(false) => out.push_str(" standalone=\"no\""),
        None => {}
    }
    out.push_str("?>");
    true
}

/// A declaration followed by `body`; with no declaration a leading newline of the body is dropped.
fn with_decl(version: Option<&str>, standalone: Option<bool>, body: &str) -> String {
    let mut out = String::new();
    if print_decl(&mut out, version, None, standalone) {
        out.push_str(body);
    } else {
        out.push_str(body.strip_prefix('\n').unwrap_or(body));
    }
    out
}

/// PG `xml_out`.
pub fn output(value: &str) -> String {
    match parse_decl(value) {
        Ok(decl) if decl.len > 0 => with_decl(decl.version.as_deref(), decl.standalone, &value[decl.len..]),
        _ => value.to_string(),
    }
}

/// PG `xml_send`: [`output`] with a declaration that names the encoding of the client, so that a reader of the bytes
/// does not take them for UTF8.
fn output_in(value: &str, encoding: i32) -> String {
    if encoding != UTF8 && encoding != SQL_ASCII
        && let Ok(decl) = parse_decl(value) {
            let mut out = String::new();
            print_decl(&mut out, decl.version.as_deref(), Some(name_of(encoding)), decl.standalone);
            out.push_str(&value[decl.len..]);
            return out;
        }
    output(value)
}

/// PG `xml_doctype_in_content`: a doctype after only blanks, comments and PIs.
fn doctype_in_content(mut s: &str) -> bool {
    loop {
        s = s.trim_start_matches([' ', '\t', '\n', '\r']);
        let end = if s.starts_with("<!--") {
            "-->"
        } else if s.starts_with("<?") {
            "?>"
        } else {
            return s.starts_with("<!DOCTYPE");
        };
        match s.find(end) {
            Some(i) => s = &s[i + end.len()..],
            None => return false,
        }
    }
}

/// A parsed value: the tree and whether it was read as a document.
#[derive(Debug)]
pub struct Parsed {
    pub doc: Doc,
    pub as_document: bool,
    pub decl: Decl,
}

/// A libxml2 warning as PostgreSQL reports it.
pub fn warning(message: String) -> PgError {
    PgError::new(SqlState::WARNING, message).with_severity(pgarbor_common::Severity::Warning)
}

/// PG `xml_parse`: check `text` as a document or as content.
pub fn parse_value(text: &str, document: bool, drop_blanks: bool) -> Result<Parsed> {
    let (code, message) = if document {
        (INVALID_DOCUMENT, "invalid XML document")
    } else {
        (INVALID_CONTENT, "invalid XML content")
    };
    let decl = match parse_decl(text) {
        Ok(d) => d,
        Err(detail) if !document => {
            return Err(PgError::new(code, "invalid XML content: invalid XML declaration").with_detail(detail))
        }
        // libxml2 reports a bad declaration of a document itself.
        Err(_) => Decl::default(),
    };
    let body = if document { text } else { text.get(decl.len..).unwrap_or("") };
    let as_document = document || doctype_in_content(body);
    let source = if as_document { text } else { body };
    let opts = Options { document: as_document, drop_blanks, strict_namespaces: false };
    match parser::parse(source, opts) {
        Ok(doc) => Ok(Parsed { doc, as_document, decl }),
        Err(detail) => Err(PgError::new(code, message).with_detail(detail)),
    }
}

/// `value IS DOCUMENT`.
pub fn is_document(value: &str) -> bool {
    parse_value(value, true, false).is_ok()
}

/// PG `xmltotext_with_options` with `INDENT`.
pub fn indent(value: &str, document: bool) -> Result<String> {
    // PG `xmltotext_with_options` reports any rejection of its parse as "not an XML document".
    let parsed = parse_value(value, document, true).map_err(|e| {
        if e.sqlstate == INVALID_DOCUMENT || e.sqlstate == INVALID_CONTENT {
            PgError::new(SqlState(*b"2200L"), "not an XML document")
        } else {
            e
        }
    })?;
    let doc = &parsed.doc;
    let style = serialize::Style { format: true, ascii_text: true, ascii_attr: false };
    let mut out = String::new();
    if parsed.as_document {
        if parsed.decl.len > 0 {
            out.push_str("<?xml version=\"");
            out.push_str(parsed.decl.version.as_deref().unwrap_or("1.0"));
            out.push_str("\" encoding=\"UTF-8\"");
            match parsed.decl.standalone {
                Some(true) => out.push_str(" standalone=\"yes\""),
                Some(false) => out.push_str(" standalone=\"no\""),
                None => {}
            }
            out.push_str("?>\n");
        }
        serialize::node(&mut out, doc, 0, style, &[]);
        if document && out.ends_with('\n') {
            out.pop();
        }
    } else {
        for (i, &child) in doc.nodes[0].children.iter().enumerate() {
            if i > 0 && doc.nodes[child].kind != Kind::Text {
                out.push('\n');
            }
            serialize::node(&mut out, doc, child, style, &[]);
        }
    }
    Ok(out)
}

/// PG `escape_xml`: text content.
pub fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#x0d;"),
            c => out.push(c),
        }
    }
    out
}

/// PG `map_xml_name_to_sql_identifier`: every `_xHHHH_` escape is replaced by its character.
pub fn unmap_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(first) = rest.chars().next() {
        let escaped = rest
            .strip_prefix("_x")
            .and_then(|r| Some((r.get(..4)?, r.get(4..)?.strip_prefix('_')?)))
            .filter(|(hex, _)| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|(hex, tail)| Some((u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)?, tail)));
        match escaped {
            Some((c, tail)) => {
                out.push(c);
                rest = tail;
            }
            None => {
                out.push(first);
                rest = &rest[first.len_utf8()..];
            }
        }
    }
    out
}

/// PG `map_sql_identifier_to_xml_name`.
pub fn map_name(ident: &str, fully_escaped: bool, escape_period: bool) -> String {
    let mut out = String::with_capacity(ident.len());
    let chars = ident.char_indices();
    for (i, c) in chars {
        let first = i == 0;
        if c == ':' && (first || fully_escaped) {
            out.push_str("_x003A_");
        } else if c == '_' && ident[i + 1..].starts_with('x') {
            out.push_str("_x005F_");
        } else if fully_escaped && first && ident.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("xml")) {
            out.push_str(if c == 'x' { "_x0078_" } else { "_x0058_" });
        } else if escape_period && c == '.' {
            out.push_str("_x002E_");
        } else {
            let valid = c == ':'
                || if first { parser::is_name_start(c) } else { parser::is_name_char(c) };
            if valid {
                out.push(c);
            } else {
                out.push_str(&format!("_x{:04X}_", u32::from(c)));
            }
        }
    }
    out
}

/// `xmlcomment(text)`.
pub fn comment(text: &str) -> Result<String> {
    if text.contains("--") || text.ends_with('-') {
        return Err(PgError::new(SqlState(*b"2200S"), "invalid XML comment"));
    }
    Ok(format!("<!--{text}-->"))
}

/// `XMLPI`: `None` when the content is NULL.
pub fn processing_instruction(target: &str, content: Option<Option<&str>>) -> Result<Option<String>> {
    let fail = |detail: String| {
        Err(PgError::new(SqlState(*b"2200T"), "invalid XML processing instruction").with_detail(detail))
    };
    if target.eq_ignore_ascii_case("xml") {
        return fail(format!("XML processing instruction target name cannot be \"{target}\"."));
    }
    let name = map_name(target, false, false);
    let mut out = format!("<?{name}");
    match content {
        Some(None) => return Ok(None),
        Some(Some(text)) => {
            if text.contains("?>") {
                return fail("XML processing instruction cannot contain \"?>\".".to_string());
            }
            out.push(' ');
            out.push_str(text.trim_start_matches(' '));
        }
        None => {}
    }
    out.push_str("?>");
    Ok(Some(out))
}

/// PG `xmlconcat`: one declaration replaces those of the values.
pub fn concat<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<String> {
    let mut body = String::new();
    let mut standalone = Some(true);
    let mut version: Option<String> = None;
    let mut no_version = false;
    for value in values {
        let decl = parse_decl(value).unwrap_or_default();
        match decl.standalone {
            None => standalone = None,
            Some(false) if standalone == Some(true) => standalone = Some(false),
            _ => {}
        }
        match (&decl.version, &version) {
            (None, _) => no_version = true,
            (Some(v), None) => version = Some(v.clone()),
            (Some(v), Some(seen)) if v != seen => no_version = true,
            _ => {}
        }
        body.push_str(&value[decl.len..]);
    }
    let version = if no_version { None } else { version };
    let mut out = String::new();
    if !no_version || standalone.is_some() {
        print_decl(&mut out, version.as_deref(), None, standalone);
    }
    out.push_str(&body);
    Ok(out)
}

/// The `STANDALONE` option of `XMLROOT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standalone {
    Yes,
    No,
    NoValue,
    Omitted,
}

/// PG `xmlroot`. `version` `None` removes the version.
pub fn root(value: &str, version: Option<&str>, standalone: Standalone) -> String {
    let decl = parse_decl(value).unwrap_or_default();
    let standalone = match standalone {
        Standalone::Yes => Some(true),
        Standalone::No => Some(false),
        Standalone::NoValue => None,
        Standalone::Omitted => decl.standalone,
    };
    let mut out = String::new();
    print_decl(&mut out, version, None, standalone);
    out.push_str(&value[decl.len..]);
    out
}

/// PG `map_sql_value_to_xml_value`: a non-null SQL value as XML character data. With `escape`, the
/// characters XML reserves are escaped unless the value is itself xml.
pub fn sql_value(ctx: &IoCtx, ty: TypeId, d: &Datum, escape: bool) -> Result<String> {
    let base = registry::base_type_and_typmod(ctx.env, ty.oid, -1).0;
    if let Datum::Array(array) = d {
        let mut out = String::new();
        for item in &array.items {
            if !item.is_null() {
                let value = sql_value(ctx, TypeId::of(array.elem), item, true)?;
                out.push_str(&format!("<element>{value}</element>"));
            }
        }
        return Ok(out);
    }
    let out = match d {
        Datum::Bool(b) => b.to_string(),
        Datum::Bytea(bytes) if ctx.config.xml_binary_hex => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02X}"));
            }
            hex
        }
        Datum::Bytea(bytes) => crate::bytea::base64_encode(bytes),
        Datum::Date(v) if *v == DATE_INFINITY || *v == DATE_NEG_INFINITY => return Err(infinite("date")),
        Datum::Timestamp(v) | Datum::TimestampTz(v) if *v == TIMESTAMP_INFINITY || *v == TIMESTAMP_NEG_INFINITY => {
            return Err(infinite("timestamp"))
        }
        Datum::Date(_) | Datum::Timestamp(_) | Datum::TimestampTz(_) => {
            let config = IoConfig { date_style: DateStyle::Iso, ..ctx.config.clone() };
            let iso = IoCtx { env: ctx.env, config: &config, now: ctx.now };
            xsd_datetime(&crate::io::output(&iso, ty, d)?, matches!(d, Datum::TimestampTz(_)))
        }
        _ => crate::io::output(ctx, ty, d)?,
    };
    Ok(if escape && base != oids::XML { escape_text(&out) } else { out })
}

fn infinite(what: &str) -> PgError {
    PgError::new(SqlState(*b"22008"), format!("{what} out of range"))
        .with_detail(format!("XML does not support infinite {what} values."))
}

/// ISO output in XML Schema form: `T` between date and time, a two-part zone offset.
fn xsd_datetime(iso: &str, zoned: bool) -> String {
    let mut out = iso.to_string();
    if let Some(at) = out.find(' ')
        && out.as_bytes().get(at + 1).is_some_and(u8::is_ascii_digit) {
            out.replace_range(at..=at, "T");
        }
    if zoned {
        let era = if out.ends_with(" BC") { out.split_off(out.len() - 3) } else { String::new() };
        if out.len() > 3 && matches!(out.as_bytes()[out.len() - 3], b'+' | b'-') {
            out.push_str(":00");
        }
        out.push_str(&era);
    }
    out
}

fn value_of(d: &Datum) -> Result<&str> {
    d.as_str().ok_or_else(|| PgError::internal("xml value is not text"))
}

/// `xml_in`: the value is checked according to `xmloption`.
pub fn input(ctx: &IoCtx, _ty: TypeId, s: &str) -> Result<Datum> {
    parse_value(s, ctx.config.xml_option_document, false)?;
    Ok(Datum::Text(s.to_string()))
}

pub fn text_output(_ctx: &IoCtx, _ty: TypeId, d: &Datum) -> Result<String> {
    Ok(output(value_of(d)?))
}

/// PG `xml_recv`: the bytes are in the encoding the declaration names, UTF-8 when it names none; they are
/// converted from that encoding to the database's, not from the client's.
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    // The declaration is ASCII, so it is read from the bytes up to its end without decoding the rest.
    let head = match buf.windows(2).position(|w| w == b"?>") {
        Some(end) => &buf[..end + 2],
        None => buf,
    };
    // PG ignores a declaration that does not parse here: the value then has no encoding, and the parse reports it.
    let decl = parse_decl(&String::from_utf8_lossy(head)).unwrap_or_default();
    let encoding = match decl.encoding.as_deref() {
        None => UTF8,
        Some(name) => encoding_id(name).ok_or_else(|| {
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid encoding name \"{name}\""))
        })?,
    };
    let text = from_client(buf, encoding, ctx.codec().server)?;
    input(ctx, ty, &text)
}

pub fn send(ctx: &IoCtx, _ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    Ok(ctx.codec().encode(&output_in(value_of(d)?, ctx.config.client_encoding))?.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indent_reports_a_rejected_document_as_not_an_xml_document() {
        // PG `xmltotext_with_options`: the parser's own message is replaced by 2200L "not an XML document".
        let err = indent("<a>", true).expect_err("rejected");
        assert_eq!(err.message, "not an XML document");
        assert_eq!(err.sqlstate, SqlState(*b"2200L"));
    }

    #[test]
    fn indent_internal_subset_decls_comments_and_pis() {
        assert_eq!(
            indent("<!DOCTYPE a [<!ELEMENT a (#PCDATA)>]><a>hi</a>", true).unwrap(),
            "<!DOCTYPE a [\n<!ELEMENT a (#PCDATA)>\n]>\n<a>hi</a>"
        );
        assert_eq!(
            indent("<!DOCTYPE a [<!ELEMENT a (b)><!ELEMENT b (#PCDATA)><!ATTLIST a id ID #IMPLIED><!ENTITY x \"hello\"><!NOTATION gif SYSTEM \"image/gif\"><?pi data?><!-- c1 --><!-- c2 --><!ENTITY y \"world\">]><a><b>&x;</b></a>", true).unwrap(),
            "<!DOCTYPE a [\n<!ELEMENT a (b)>\n<!ELEMENT b (#PCDATA)>\n<!ATTLIST a id ID #IMPLIED>\n<!ENTITY x \"hello\">\n<!NOTATION gif SYSTEM \"image/gif\">\n<?pi data?><!-- c1 --><!-- c2 --><!ENTITY y \"world\">\n]>\n<a>\n  <b>&x;</b>\n</a>"
        );
        assert_eq!(
            indent("<!DOCTYPE a [<!-- c --><!ELEMENT a (#PCDATA)>]><a>hi</a>", true).unwrap(),
            "<!DOCTYPE a [\n<!-- c --><!ELEMENT a (#PCDATA)>\n]>\n<a>hi</a>"
        );
        assert_eq!(
            indent("<!DOCTYPE a [<!ELEMENT a EMPTY><!-- c -->]><a/>", true).unwrap(),
            "<!DOCTYPE a [\n<!ELEMENT a EMPTY>\n<!-- c -->]>\n<a/>"
        );
        assert_eq!(
            indent("<!DOCTYPE a [<!ELEMENT a (b*)><!ELEMENT b (#PCDATA)>]><a><b/></a>", true).unwrap(),
            "<!DOCTYPE a [\n<!ELEMENT a (b*)>\n<!ELEMENT b (#PCDATA)>\n]>\n<a>\n  <b/>\n</a>"
        );
        // PI before/between decls matches libxml2 `xmlDtdDumpOutput` (no trailing newline).
        assert_eq!(
            indent("<!DOCTYPE a [<!ELEMENT a (#PCDATA)><?pi x?><!ELEMENT b (#PCDATA)>]><a>hi</a>", true).unwrap(),
            "<!DOCTYPE a [\n<!ELEMENT a (#PCDATA)>\n<?pi x?><!ELEMENT b (#PCDATA)>\n]>\n<a>hi</a>"
        );
    }

    #[test]
    fn indent_internal_subset_empty_and_external() {
        assert_eq!(indent("<!DOCTYPE a []><a>hi</a>", true).unwrap(), "<!DOCTYPE a>\n<a>hi</a>");
        assert_eq!(indent("<!DOCTYPE a [   ]><a>hi</a>", true).unwrap(), "<!DOCTYPE a>\n<a>hi</a>");
        assert_eq!(indent("<!DOCTYPE a [<!-- c -->]><a>hi</a>", true).unwrap(), "<!DOCTYPE a>\n<a>hi</a>");
        assert_eq!(indent("<!DOCTYPE a [<?pi x?>]><a>hi</a>", true).unwrap(), "<!DOCTYPE a>\n<a>hi</a>");
        assert_eq!(
            indent("<!DOCTYPE a SYSTEM 'foo.dtd' [<!ELEMENT a (#PCDATA)>]><a>hi</a>", true).unwrap(),
            "<!DOCTYPE a SYSTEM \"foo.dtd\" [\n<!ELEMENT a (#PCDATA)>\n]>\n<a>hi</a>"
        );
        assert_eq!(
            indent("<!DOCTYPE a SYSTEM 'foo\"[bar.dtd' [<!ELEMENT a (#PCDATA)>]><a>hi</a>", true).unwrap(),
            "<!DOCTYPE a SYSTEM 'foo\"[bar.dtd' [\n<!ELEMENT a (#PCDATA)>\n]>\n<a>hi</a>"
        );
        assert_eq!(
            indent("<!DOCTYPE a PUBLIC \"-//W3C//DTD X//EN\" 'foo.dtd' [<!ELEMENT a (#PCDATA)>]><a>hi</a>", true).unwrap(),
            "<!DOCTYPE a PUBLIC \"-//W3C//DTD X//EN\" \"foo.dtd\" [\n<!ELEMENT a (#PCDATA)>\n]>\n<a>hi</a>"
        );
        assert_eq!(
            indent("<!DOCTYPE a SYSTEM \"foo.dtd\" []><a>hi</a>", true).unwrap(),
            "<!DOCTYPE a SYSTEM \"foo.dtd\">\n<a>hi</a>"
        );
    }

    #[test]
    fn indent_internal_subset_quoted_delimiters_and_eol() {
        let src = "<!DOCTYPE a [<!ENTITY x \"a>b]c--d\"><!ATTLIST a attr CDATA '1>2]3'><!-- x>y]z --><?pi p>q]r?>]><a>&x;</a>";
        assert_eq!(
            indent(src, true).unwrap(),
            "<!DOCTYPE a [\n<!ENTITY x \"a>b]c--d\">\n<!ATTLIST a attr CDATA '1>2]3'>\n<!-- x>y]z --><?pi p>q]r?>]>\n<a>&x;</a>"
        );
        assert_eq!(
            indent("<!DOCTYPE a [\r\n<!ELEMENT a (#PCDATA)>\r\n]><a>hi\r\nthere</a>", true).unwrap(),
            "<!DOCTYPE a [\n<!ELEMENT a (#PCDATA)>\n]>\n<a>hi\nthere</a>"
        );
    }

    #[test]
    fn indent_internal_subset_entity_ref_content_mode_decl_and_no_indent() {
        // Entity ref as mixed sibling suppresses inner indentation.
        assert_eq!(
            indent("<!DOCTYPE a [<!ENTITY x \"hello\">]><a>&x;<b/></a>", true).unwrap(),
            "<!DOCTYPE a [\n<!ENTITY x \"hello\">\n]>\n<a>&x;<b/></a>"
        );
        // CONTENT mode treats a leading DOCTYPE as a document and keeps the trailing newline.
        assert_eq!(
            indent("<!DOCTYPE a [<!ENTITY x \"hi\">]><a>&x;</a>", false).unwrap(),
            "<!DOCTYPE a [\n<!ENTITY x \"hi\">\n]>\n<a>&x;</a>\n"
        );
        // XML declaration emits UTF-8 header; non-ASCII stays literal in DTD and is escaped in text.
        assert_eq!(
            indent("<?xml version=\"1.0\" standalone=\"yes\"?><!DOCTYPE a [<!ENTITY x \"café\">]><a>café &x;</a>", true).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<!DOCTYPE a [\n<!ENTITY x \"café\">\n]>\n<a>caf&#xE9; &x;</a>"
        );
        // NO INDENT (format: false) preserves the exact original DOCTYPE text.
        let raw = "<!DOCTYPE a [<!ELEMENT a (#PCDATA)><!ENTITY x \"hi\">]><a>&x;</a>";
        let parsed = parse_value(raw, true, false).unwrap();
        let mut out = String::new();
        let style = serialize::Style { format: false, ascii_text: false, ascii_attr: false };
        serialize::node(&mut out, &parsed.doc, 0, style, &[]);
        assert_eq!(out, "<!DOCTYPE a [<!ELEMENT a (#PCDATA)><!ENTITY x \"hi\">]>\n<a>&x;</a>\n");
    }
}
