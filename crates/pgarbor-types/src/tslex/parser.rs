//! The `default` text-search parser: splits a document into the 23 token classes of PostgreSQL's
//! `wparser_def.c`. It is a backtracking state machine: a rule may look ahead (`Push`) and the
//! machine returns to the saved position (`Pop`) when the guess fails.

use super::chartab::{ALPHA, MARKS};
use pgarbor_common::{PgError, Result, SqlState};

/// `(alias, description)` of every token type; the token id is the index plus one.
pub const TOKEN_TYPES: [(&str, &str); 23] = [
    ("asciiword", "Word, all ASCII"),
    ("word", "Word, all letters"),
    ("numword", "Word, letters and digits"),
    ("email", "Email address"),
    ("url", "URL"),
    ("host", "Host"),
    ("sfloat", "Scientific notation"),
    ("version", "Version number"),
    ("hword_numpart", "Hyphenated word part, letters and digits"),
    ("hword_part", "Hyphenated word part, all letters"),
    ("hword_asciipart", "Hyphenated word part, all ASCII"),
    ("blank", "Space symbols"),
    ("tag", "XML tag"),
    ("protocol", "Protocol head"),
    ("numhword", "Hyphenated word, letters and digits"),
    ("asciihword", "Hyphenated word, all ASCII"),
    ("hword", "Hyphenated word, all letters"),
    ("url_path", "URL path"),
    ("file", "File or path name"),
    ("float", "Decimal notation"),
    ("int", "Signed integer"),
    ("uint", "Unsigned integer"),
    ("entity", "XML entity"),
];

pub const ASCIIWORD: u8 = 1;
pub const WORD: u8 = 2;
pub const NUMWORD: u8 = 3;
pub const EMAIL: u8 = 4;
pub const URL: u8 = 5;
pub const HOST: u8 = 6;
pub const SFLOAT: u8 = 7;
pub const VERSION: u8 = 8;
pub const NUMPART: u8 = 9;
pub const PART: u8 = 10;
pub const ASCIIPART: u8 = 11;
pub const SPACE: u8 = 12;
pub const TAG: u8 = 13;
pub const PROTOCOL: u8 = 14;
pub const NUMHWORD: u8 = 15;
pub const ASCIIHWORD: u8 = 16;
pub const HWORD: u8 = 17;
pub const URLPATH: u8 = 18;
pub const FILEPATH: u8 = 19;
pub const DECIMAL: u8 = 20;
pub const SIGNEDINT: u8 = 21;
pub const UNSIGNEDINT: u8 = 22;
pub const ENTITY: u8 = 23;

/// One token: its type id and text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: u8,
    pub text: &'a str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum S {
    Base,
    NumWord,
    AsciiWord,
    Word,
    UInt,
    SignedIntFirst,
    SignedInt,
    Space,
    UDecimalFirst,
    UDecimal,
    DecimalFirst,
    Decimal,
    VerVersion,
    SemVerVersion,
    VersionFirst,
    Version,
    MantissaFirst,
    MantissaSign,
    Mantissa,
    EntityFirst,
    Entity,
    EntityNumFirst,
    EntityNum,
    EntityHexFirst,
    EntityHex,
    EntityEnd,
    TagFirst,
    XmlBegin,
    TagCloseFirst,
    TagName,
    TagBeginEnd,
    Tag,
    TagQuote,
    TagDQuote,
    TagEscape,
    TagEnd,
    CommentFirst,
    CommentLast,
    Comment,
    CloseCommentFirst,
    CloseCommentLast,
    CommentEnd,
    HostFirstDomain,
    HostDomainSecond,
    HostDomain,
    PortFirst,
    Port,
    HostFirstAN,
    Host,
    Email,
    FileFirst,
    FileTwiddle,
    PathFirst,
    PathFirstFirst,
    PathSecond,
    File,
    FileNext,
    UrlPathFirst,
    UrlPathStart,
    UrlPath,
    Furl,
    ProtocolFirst,
    ProtocolSecond,
    ProtocolEnd,
    HAsciiWordFirst,
    HAsciiWord,
    HWordFirst,
    HWord,
    HNumWordFirst,
    HNumWord,
    HDigitLookahead,
    Hyphen,
    HyphenHyphen,
    HWordPart,
    HAsciiWordPart,
    HNumWordPart,
    HUInt,
}

#[derive(Clone, Copy)]
enum When {
    Any,
    Eof,
    C(u8),
    Alnum,
    Alpha,
    Digit,
    Ascii,
    XDigit,
    Blank,
    Mark,
    Ignored,
    NotAlnum,
    UrlChar,
    /// The caller only asked whether a host starts here.
    StopHost,
    /// A host name follows.
    HostAhead,
    /// A URL path follows.
    PathAhead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Do {
    /// Consume the character.
    Next,
    /// Save the position, then consume.
    Push,
    /// Return to the saved position.
    Pop,
    /// Consume and forget the most recently saved position.
    Commit,
    /// Fold the current position into the saved one and consume.
    Merge,
    /// Look at the same character in another state.
    Rerun,
    /// Look at the same character again, forgetting all saved positions.
    RerunClear,
    /// Emit a token.
    Emit(u8),
    /// Emit a token and forget the most recently saved position.
    EmitCommit(u8),
    /// Emit a token and forget all saved positions.
    EmitClear(u8),
}

#[derive(Clone, Copy)]
enum Special {
    None,
    /// `<script>` and `<style>` bodies are not text.
    Tags,
    /// Rescan the URL as host plus path.
    Url,
    /// Rescan the hyphenated word as its parts.
    Hyphen,
    /// Give back the digits of a version that was really a signed number.
    Rewind,
}

#[derive(Clone, Copy)]
struct Rule(When, Do, Option<S>, Special);

const fn r(when: When, act: Do, to: S) -> Rule {
    Rule(when, act, Some(to), Special::None)
}
const fn stay(when: When, act: Do) -> Rule {
    Rule(when, act, None, Special::None)
}
const fn emit(when: When, kind: u8) -> Rule {
    Rule(when, Do::Emit(kind), Some(S::Base), Special::None)
}
const POP_EOF: Rule = stay(When::Eof, Do::Pop);
const POP: Rule = stay(When::Any, Do::Pop);

#[path = "parser_rules.rs"]
mod rules_table;
use rules_table::rules;

fn in_ranges(c: char, ranges: &[(u32, u32)]) -> bool {
    let c = c as u32;
    let after = ranges.partition_point(|&(lo, _)| lo <= c);
    after > 0 && c <= ranges[after - 1].1
}

/// Printable ASCII other than the characters RFC 3986 disallows.
fn is_url_char(c: char) -> bool {
    c.is_ascii_graphic() && !"\"<>\\^`{|}".contains(c)
}

fn is_alpha(c: char) -> bool {
    c.is_ascii_alphabetic() || (!c.is_ascii() && in_ranges(c, ALPHA))
}

/// A non-ASCII character that continues a word but cannot start one.
fn is_mark(c: char) -> bool {
    !c.is_ascii() && in_ranges(c, MARKS)
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
        || (!c.is_ascii() && c.is_whitespace() && !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}'))
}

#[derive(Clone, Copy)]
struct Position {
    byte: usize,
    token_len: usize,
    state: S,
    /// The rule that saved this position; matching resumes after it.
    resume: usize,
}

/// Look-ahead parses nest once per `@` or `/`; this bounds the nesting on hostile input.
const MAX_DEPTH: u32 = 64;

fn is_host_entry_source(state: S) -> bool {
    matches!(state, S::AsciiWord | S::UInt | S::NumWord)
}

fn is_host_state(state: S) -> bool {
    matches!(
        state,
        S::HostFirstDomain
            | S::HostFirstAN
            | S::Host
            | S::HostDomainSecond
            | S::HostDomain
            | S::PortFirst
            | S::Port
            | S::Email
    )
}

struct Machine<'a> {
    text: &'a str,
    current: Position,
    saved: Vec<Position>,
    host_only: bool,
    ignore: bool,
    depth: u32,
    /// Set once a `<!--` has scanned to EOF without finding `-->`: no later one can.
    unclosed_comment: bool,
    /// Active scan from `AsciiWord`/`UInt`/`NumWord` into a host or email state: `(from, max_byte)`.
    host_probe: Option<(usize, usize)>,
    /// Span of the most recent failed host/email scan; no later entry inside it can succeed.
    dead_host: Option<(usize, usize)>,
}

impl<'a> Machine<'a> {
    fn new(text: &'a str, state: S, depth: u32) -> Self {
        Machine {
            text,
            current: Position { byte: 0, token_len: 0, state, resume: 0 },
            saved: Vec::new(),
            host_only: false,
            ignore: false,
            depth,
            unclosed_comment: false,
            host_probe: None,
            dead_host: None,
        }
    }

    /// Run a nested parse from the current position; on a token of `want`, consume it.
    fn look_ahead(&mut self, state: S, host_only: bool, want: u8) -> Result<bool> {
        if self.depth >= MAX_DEPTH {
            return Err(PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded"));
        }
        let mut inner = Machine::new(&self.text[self.current.byte..], state, self.depth + 1);
        inner.host_only = host_only;
        match inner.next()? {
            Some(token) if token.kind == want => {
                self.current.byte += token.text.len();
                self.current.token_len += token.text.len();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn matches(&mut self, when: When, c: Option<char>) -> Result<bool> {
        Ok(match (when, c) {
            (When::Any, _) => true,
            (When::Eof, c) => c.is_none(),
            (When::Ignored, _) => self.ignore,
            (When::StopHost, _) => std::mem::take(&mut self.host_only),
            (When::HostAhead, _) => self.look_ahead(S::Base, true, HOST)?,
            (When::PathAhead, _) => self.look_ahead(S::UrlPathFirst, false, URLPATH)?,
            (_, None) => false,
            (When::C(want), Some(c)) => c == char::from(want),
            (When::Alnum, Some(c)) => c.is_ascii_digit() || is_alpha(c),
            (When::NotAlnum, Some(c)) => !(c.is_ascii_digit() || is_alpha(c)),
            (When::Alpha, Some(c)) => is_alpha(c),
            (When::Digit, Some(c)) => c.is_ascii_digit(),
            (When::Ascii, Some(c)) => c.is_ascii_alphabetic(),
            (When::XDigit, Some(c)) => c.is_ascii_hexdigit(),
            (When::Blank, Some(c)) => is_blank(c),
            (When::Mark, Some(c)) => is_mark(c),
            (When::UrlChar, Some(c)) => is_url_char(c),
        })
    }

    fn special(&mut self, special: Special, start: usize) {
        match special {
            Special::None => {}
            Special::Tags => {
                let tag = self.text.as_bytes()[start..self.current.byte].to_ascii_lowercase();
                match tag.as_slice() {
                    b"</script" | b"</style" => self.ignore = false,
                    b"<script" | b"<style" => self.ignore = true,
                    _ => {}
                }
            }
            Special::Url => {
                self.host_only = true;
                self.current.byte -= self.current.token_len;
            }
            Special::Hyphen => self.current.byte -= self.current.token_len,
            // A signed version number: the sign (one ASCII byte) is a blank of
            // its own and the digits are read again as an unsigned number.
            Special::Rewind => {
                self.current.byte = start + 1;
                self.current.token_len = 1;
            }
        }
    }

    fn next(&mut self) -> Result<Option<Token<'a>>> {
        let text = self.text;
        if self.current.byte >= text.len() {
            return Ok(None);
        }
        let start = self.current.byte;
        self.current.token_len = 0;
        let mut from = 0;
        loop {
            let c = text[self.current.byte..].chars().next();
            let width = c.map_or(0, char::len_utf8);
            let table = rules(self.current.state);
            let mut index = from;
            from = 0;
            // Every table ends in a rule that matches whatever the earlier ones did not.
            while index + 1 < table.len() {
                let rule = &table[index];
                let skip_dead_host = rule.1 == Do::Push
                    && is_host_entry_source(self.current.state)
                    && rule.2.is_some_and(is_host_state)
                    && self
                        .dead_host
                        .is_some_and(|(lo, hi)| lo <= self.current.byte && self.current.byte <= hi);
                if !skip_dead_host && self.matches(rule.0, c)? {
                    break;
                }
                index += 1;
            }
            let Some(&Rule(when, mut act, mut to, special)) = table.get(index) else {
                return Err(PgError::internal("text search parser rule table"));
            };
            if index + 1 == table.len() && !self.matches(when, c)? {
                return Err(PgError::internal("text search parser has no rule"));
            }
            if self.current.state == S::CommentLast && to == Some(S::Comment) && self.unclosed_comment {
                act = Do::Pop;
                to = None;
            }
            if let Some((_, max_byte)) = self.host_probe.as_mut() {
                *max_byte = (*max_byte).max(self.current.byte);
            }
            self.special(special, start);
            let mut found = None;
            match act {
                Do::Push => {
                    if self.host_probe.is_none()
                        && is_host_entry_source(self.current.state)
                        && to.is_some_and(is_host_state)
                    {
                        self.host_probe = Some((self.current.byte, self.current.byte));
                    }
                    let mut saved = self.current;
                    saved.resume = index + 1;
                    self.saved.push(saved);
                }
                Do::Pop => {
                    if self.current.byte >= text.len()
                        && matches!(self.current.state, S::Comment | S::CloseCommentFirst | S::CloseCommentLast)
                    {
                        self.unclosed_comment = true;
                    }
                    match self.saved.pop() {
                        Some(saved) => {
                            if let Some(probe) = self.host_probe
                                && is_host_entry_source(saved.state) {
                                    self.dead_host = Some(probe);
                                    self.host_probe = None;
                                }
                            self.current = saved;
                            from = saved.resume;
                        }
                        // Only a look-ahead starts with nothing saved: its guess failed.
                        None => return Ok(None),
                    }
                }
                Do::Commit => {
                    self.saved.pop();
                }
                Do::Merge => match self.saved.pop() {
                    // As in PostgreSQL, the next character is matched from where the
                    // escape was seen, so an escape at the end of input discards it all.
                    Some(saved) => {
                        self.current.state = saved.state;
                        from = saved.resume;
                    }
                    None => return Err(PgError::internal("text search parser position stack")),
                },
                Do::RerunClear => {
                    self.host_probe = None;
                    self.saved.clear();
                }
                Do::Emit(kind) | Do::EmitCommit(kind) | Do::EmitClear(kind) => {
                    self.host_probe = None;
                    found = Some((kind, self.current.token_len));
                    self.current.token_len = 0;
                    match act {
                        Do::EmitCommit(_) => {
                            self.saved.pop();
                        }
                        Do::EmitClear(_) => self.saved.clear(),
                        _ => {}
                    }
                }
                Do::Next | Do::Rerun => {}
            }
            if let Some(to) = to {
                self.current.state = to;
            }
            if let Some((kind, len)) = found {
                // An empty token that moves nothing would be found forever.
                if len == 0 && self.current.byte == start {
                    return Err(PgError::internal("text search parser made no progress"));
                }
                let text = text.get(start..start + len).ok_or_else(|| PgError::internal("text search token bounds"))?;
                return Ok(Some(Token { kind, text }));
            }
            let rerun = matches!(act, Do::Rerun | Do::RerunClear);
            if self.current.byte >= text.len() && !rerun {
                return Ok(None);
            }
            if rerun || act == Do::Pop {
                continue;
            }
            self.current.byte += width;
            self.current.token_len += width;
        }
    }
}

/// [`parse`] in a database with `encoding`. The libc locale of a single-byte database is `C`, in which only
/// ASCII characters are letters.
pub fn parse_in(encoding: i32, input: &str) -> Result<Vec<Token<'_>>> {
    if input.is_ascii() || encoding == crate::text::encoding::UTF8 {
        return parse(input);
    }
    // Blanks of the same length keep the offsets.
    let blank = |c: char| match c.len_utf8() {
        1 => c,
        2 => '\u{a0}',
        3 => '\u{2003}',
        _ => '\u{f0000}',
    };
    let masked: String = input.chars().map(blank).collect();
    let offset = |token: &Token| token.text.as_ptr() as usize - masked.as_ptr() as usize;
    let tokens = parse(&masked)?;
    let own = |t: &Token| Some(Token { kind: t.kind, text: input.get(offset(t)..offset(t) + t.text.len())? });
    Ok(tokens.iter().filter_map(own).collect())
}

/// All tokens of `text`, in the order the parser reports them.
pub fn parse(text: &str) -> Result<Vec<Token<'_>>> {
    let mut machine = Machine::new(text, S::Base, 0);
    let mut out = Vec::new();
    while let Some(token) = machine.next()? {
        out.push(token);
    }
    Ok(out)
}

#[cfg(test)]
mod signed_version_tests {
    #[test]
    fn sign_is_a_blank_before_a_version() {
        for (input, expected) in [("-1.2.3", vec!["-", "1.2.3"]), ("+1.2.3.4", vec!["+", "1.2.3.4"])] {
            let tokens: Vec<_> = super::parse(input).unwrap().iter().map(|t| t.text).collect();
            assert_eq!(tokens, expected);
        }
    }
}
