//! Full text search (lease FTS-01): `tsvector`, `tsquery`, the default word parser, the builtin
//! dictionaries and configurations, matching, ranking and headlines.
pub mod build;
pub mod config;
pub mod funcs;
pub mod headline;
pub mod matching;
pub mod parser;
pub mod query;
pub mod rank;
pub mod rewrite;
pub mod vector;

pub use config::{ConfigDef, DictDef};
pub use query::TsQuery;
pub use vector::TsVector;

use pgarbor_common::{PgError, Result, Severity, SqlState};

/// Lease named by text-search `0A000` errors.
pub(crate) const LEASE: &str = "FTS-01";

pub(crate) fn syntax_error(what: &str, input: &str) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, format!("syntax error in {what}: \"{input}\""))
}

pub(crate) fn too_long(message: String) -> PgError {
    PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, message)
}

pub(crate) fn notice(message: String) -> PgError {
    let mut e = PgError::new(SqlState::SUCCESSFUL_COMPLETION, message);
    e.severity = Severity::Notice;
    e
}

/// The notice `tsqueryin` raises for a query without lexemes.
pub fn input_notice(query: &TsQuery, input: &str) -> Option<PgError> {
    query.is_empty().then(|| notice(format!("text-search query doesn't contain lexemes: \"{input}\"")))
}

/// A lexeme is a NUL-terminated string in the binary and stored formats, and no server encoding
/// admits the byte.
pub(crate) fn check_no_nul(word: &str) -> Result<()> {
    if word.contains('\0') {
        return Err(PgError::new(
            SqlState::CHARACTER_NOT_IN_REPERTOIRE,
            "invalid byte sequence for encoding \"UTF8\": 0x00",
        ));
    }
    Ok(())
}

pub(crate) fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

pub(crate) fn weight_letter(weight: u16) -> char {
    match weight {
        3 => 'A',
        2 => 'B',
        1 => 'C',
        _ => 'D',
    }
}

/// Quote a lexeme the way `tsvector` and `tsquery` output do.
pub(crate) fn push_quoted(out: &mut String, word: &str) {
    out.push('\'');
    for c in word.chars() {
        if c == '\'' || c == '\\' {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
}

/// Reader of the binary formats.
pub(crate) struct Wire<'a> {
    pub buf: &'a [u8],
}

impl Wire<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.buf.split_first_chunk::<N>()?;
        self.buf = rest;
        Some(*head)
    }
    pub fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|b| b[0])
    }
    pub fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_be_bytes)
    }
    pub fn i32(&mut self) -> Option<i32> {
        self.take().map(i32::from_be_bytes)
    }
    pub fn cstring(&mut self) -> Option<String> {
        let end = self.buf.iter().position(|b| *b == 0)?;
        let s = std::str::from_utf8(&self.buf[..end]).ok()?.to_string();
        self.buf = &self.buf[end + 1..];
        Some(s)
    }
}

/// `Result` alias used by the submodules.
pub(crate) type TsResult<T> = Result<T>;
