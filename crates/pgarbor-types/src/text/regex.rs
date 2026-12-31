//! POSIX regular expressions (PostgreSQL ARE flavor) and the regexp_* functions (TYPE-13).
//! Lease TYP-17 (opus). See amendment request `contracts/amendments/pgarbor-types-01-regex-engine.md`.
//!
//! PG18 reference: `src/backend/regex/*` (Henry Spencer's ARE engine: `regcomp.c`, `regexec.c`),
//! `utils/adt/regexp.c` (SQL functions, flag parsing, `regexp_matches` setup, replacement strings),
//! docs: "9.7.3 POSIX Regular Expressions" (ARE syntax, escapes `\d \s \w \m \M \y \Y`, `[[:alpha:]]`,
//! back references `\1`, lookahead/lookbehind `(?=` `(?!` `(?<=` `(?<!`, non-greedy quantifiers,
//! embedded options `(?i)`, `***=` literal prefix).
//!
//! No regex crate is a dependency (frozen deps). This lease writes a self-contained backtracking
//! engine implementing ARE semantics, including PG's leftmost-LONGEST rule for the overall match when
//! the RE's greediness is "greedy" (PG determines a whole-RE greediness from its first quantifier;
//! see regex README "Greediness"). Matching works on chars (code points), case-insensitivity via the
//! simple lowercase mapping.
//!
//! Owned procs (ImplModule::Regex): `textregexeq textregexne texticregexeq texticregexne nameregexeq
//! nameregexne nameicregexeq nameicregexne` (`~ !~ ~* !~*`), `textregexsubstr` (`substring(s from re)`:
//! first parenthesized subexpression if any, else whole match; NULL if no match), SQL-language
//! `substring(text, text, text)` (oid 2074, SIMILAR form: `textregexsubstr(s, similar_to_escape(p, e))`),
//! `textregexreplace_noopt textregexreplace textregexreplace_extended* ` (replacement escapes `\1`..`\9`, `\&`,
//! `\\`; flag `g` replaces all; PG16 start/N args), `regexp_match(_no_flags)` (text[] of captures or the
//! whole match; NULL when none), `regexp_matches(_no_flags)` (SRF of text[]; flag `g` = all matches),
//! `regexp_split_to_array(_no_flags)`, `regexp_split_to_table(_no_flags)` (SRF), `regexp_count*`,
//! `regexp_instr*`, `regexp_like*`, `regexp_substr*`.
//!
//! Flags (string arg): `i` case-insensitive, `c` case-sensitive (default), `g` global (only where
//! allowed; `regexp_match` with `g` → 22023 `regexp_match() does not support the "global" option`
//! with HINT `Use the regexp_matches function instead.`), `n`/`m` newline-sensitive, `s` (default),
//! `p` partial newline-sensitive, `w` inverse partial, `x` expanded syntax, `q` literal pattern,
//! `b` BRE, `e` ERE, `t` tight. Unknown → 22023 `invalid regular expression option: "z"`.
//! Compile errors → 2201B `invalid regular expression: <reason>` with PG's reason strings, e.g.
//! `parentheses () not balanced`, `brackets [] not balanced`, `invalid repetition count(s)`,
//! `quantifier operand invalid`, `invalid escape \ sequence`, `invalid backreference number`.
//!
//! Implementation notes (TYP-17):
//! - The engine parses the pattern to an AST, compiles it to a small instruction set and runs it
//!   on an explicit backtracking stack (no recursion except for look-around bodies), over `char`s.
//! - Overall match length follows PG: when the RE is "greedy" (decided by its first quantifier) the
//!   leftmost start is kept and every alternative path is explored to find the LONGEST match (paths
//!   ending at the end of the subject short-circuit); when the first quantifier is non-greedy the first
//!   path in priority order wins. `is_match` only needs existence, so it stops at the first path.
//! - `RegexFlags` has no field for the `e` (plain ERE) option; it is encoded as `basic && literal`
//!   (a combination that is otherwise meaningless). See `contract_breaks` in the lease report.
//! - Backtracking is bounded by a step budget; exhaustion raises 2201B
//!   `regular expression failed: regular expression is too complex`.
use crate::text::encoding::{
    announced_length, decode_raw_bytes, encode_raw_bytes, has_raw_bytes, mb2wchar_with_offsets,
    server_bytes, UTF8,
};
use crate::catalog_data::BuiltinProc;
use crate::text::locale::Ctype;
use crate::func::FuncImpl;
use pgarbor_common::{PgError, Result, SqlState};
use std::cell::RefCell;
use std::sync::Arc;

/// Parsed regex flags (see module docs).
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegexFlags {
    pub case_insensitive: bool,
    pub global: bool,
    pub newline_sensitive: bool,
    pub partial_newline: bool,
    pub inverse_partial_newline: bool,
    pub expanded: bool,
    pub literal: bool,
    pub basic: bool,
    /// Character classes and case of the collation the expression runs under.
    pub ctype: Ctype,
    /// The single-byte encoding of the database, whose bytes order the ranges of a bracket expression.
    pub byte_order: Option<i32>,
}

/// A compiled regular expression. Opaque: the private fields belong to lease TYP-17.
// CONTRACT
#[derive(Clone, Debug)]
pub struct Regex {
    pattern: String,
    flags: RegexFlags,
    prog: Arc<Program>,
}

/// One match: byte ranges into the subject (`None` for non-participating groups).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegexMatch {
    /// Whole-match byte range.
    pub whole: (usize, usize),
    /// Parenthesized capture groups 1..=n in order.
    pub groups: Vec<Option<(usize, usize)>>,
}

impl Regex {
    /// The source pattern.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
    /// The flags it was compiled with.
    pub fn flags(&self) -> RegexFlags {
        self.flags
    }
}

// ---------------------------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------------------------

const E_BADPAT: &str = "invalid regexp (reg version 0.8)";
const E_ECOLLATE: &str = "invalid collating element";
const E_ECTYPE: &str = "invalid character class";
const E_ESCAPE: &str = "invalid escape \\ sequence";
const E_SUBREG: &str = "invalid backreference number";
const E_BRACK: &str = "brackets [] not balanced";
const E_PAREN: &str = "parentheses () not balanced";
const E_BRACE: &str = "braces {} not balanced";
const E_BADBR: &str = "invalid repetition count(s)";
const E_ERANGE: &str = "invalid character range";
const E_BADRPT: &str = "quantifier operand invalid";
const E_BADOPT: &str = "invalid embedded option";
const E_TOOBIG: &str = "regular expression is too complex";

type PResult<T> = std::result::Result<T, &'static str>;

fn compile_error(msg: &str) -> PgError {
    PgError::new(SqlState::INVALID_REGULAR_EXPRESSION, format!("invalid regular expression: {msg}"))
}

fn exec_error(msg: &str) -> PgError {
    PgError::new(SqlState::INVALID_REGULAR_EXPRESSION, format!("regular expression failed: {msg}"))
}

fn bad_param(name: &str, v: i32) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{name}\": {v}"))
}

// ---------------------------------------------------------------------------------------------
// Flags
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flavor {
    Are,
    Ere,
    Bre,
    Quote,
}

/// Parse a flags string (`"gi"`). Errors per module docs.
// CONTRACT
pub fn parse_flags(flags: &str) -> Result<RegexFlags> {
    let mut f = RegexFlags::default();
    let mut flavor = Flavor::Are;
    let mut nlstop = false;
    let mut nlanch = false;
    for ch in flags.chars() {
        match ch {
            'g' => f.global = true,
            'b' => flavor = Flavor::Bre,
            'c' => f.case_insensitive = false,
            'e' => flavor = Flavor::Ere,
            'i' => f.case_insensitive = true,
            'm' | 'n' => {
                nlstop = true;
                nlanch = true;
            }
            'p' => {
                nlstop = true;
                nlanch = false;
            }
            'q' => flavor = Flavor::Quote,
            's' => {
                nlstop = false;
                nlanch = false;
            }
            't' => f.expanded = false,
            'w' => {
                nlstop = false;
                nlanch = true;
            }
            'x' => f.expanded = true,
            other => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid regular expression option: \"{other}\""),
                ))
            }
        }
    }
    f.newline_sensitive = nlstop && nlanch;
    f.partial_newline = nlstop && !nlanch;
    f.inverse_partial_newline = nlanch && !nlstop;
    match flavor {
        Flavor::Are => {}
        Flavor::Bre => f.basic = true,
        Flavor::Quote => f.literal = true,
        Flavor::Ere => {
            f.basic = true;
            f.literal = true;
        }
    }
    Ok(f)
}

fn flag_bits(f: &RegexFlags) -> u16 {
    (f.case_insensitive as u16)
        | ((f.global as u16) << 1)
        | ((f.newline_sensitive as u16) << 2)
        | ((f.partial_newline as u16) << 3)
        | ((f.inverse_partial_newline as u16) << 4)
        | ((f.expanded as u16) << 5)
        | ((f.literal as u16) << 6)
        | ((f.basic as u16) << 7)
        | ((f.ctype as u16) << 8)
        // Encodings are numbered below 64.
        | ((f.byte_order.map_or(0, |e| e as u16 + 1)) << 10)
}

// ---------------------------------------------------------------------------------------------
// Character sets and classes
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Alnum,
    Alpha,
    Ascii,
    Blank,
    Cntrl,
    Digit,
    Graph,
    Lower,
    Print,
    Punct,
    Space,
    Upper,
    Xdigit,
    Word,
}

fn class_by_name(name: &str) -> Option<Class> {
    Some(match name {
        "alnum" => Class::Alnum,
        "alpha" => Class::Alpha,
        "ascii" => Class::Ascii,
        "blank" => Class::Blank,
        "cntrl" => Class::Cntrl,
        "digit" => Class::Digit,
        "graph" => Class::Graph,
        "lower" => Class::Lower,
        "print" => Class::Print,
        "punct" => Class::Punct,
        "space" => Class::Space,
        "upper" => Class::Upper,
        "xdigit" => Class::Xdigit,
        _ => return None,
    })
}

fn class_has(cl: Class, c: char, ctype: Ctype) -> bool {
    match cl {
        Class::Alnum => ctype.is_alnum(c),
        Class::Alpha => ctype.is_alpha(c),
        Class::Ascii => c.is_ascii(),
        Class::Blank => c == ' ' || c == '\t',
        Class::Cntrl => ctype.is_control(c),
        Class::Digit => ctype.is_digit(c),
        Class::Graph if ctype == Ctype::Ascii => c.is_ascii_graphic(),
        Class::Graph => !c.is_whitespace() && !c.is_control(),
        Class::Lower => ctype.is_lower(c),
        Class::Print if ctype == Ctype::Ascii => c == ' ' || c.is_ascii_graphic(),
        Class::Print => !c.is_control(),
        Class::Punct => ctype.is_punct(c),
        Class::Space => ctype.is_space(c),
        Class::Upper => ctype.is_upper(c),
        Class::Xdigit => c.is_ascii_hexdigit(),
        Class::Word => ctype.is_alnum(c) || c == '_',
    }
}

#[derive(Debug)]
struct CharSet {
    neg: bool,
    ranges: Vec<(char, char)>,
    classes: Vec<(Class, bool)>,
    byte_order: Option<i32>,
}

/// The number PostgreSQL orders `c` by (`pg_wchar`): its byte in a single-byte database, else its code point.
fn range_rank(c: char, byte_order: Option<i32>) -> u32 {
    let byte = byte_order.filter(|_| !c.is_ascii()).and_then(|encoding| {
        server_bytes(encoding, c.encode_utf8(&mut [0; 4])).first().copied()
    });
    byte.map_or(u32::from(c), u32::from)
}

impl CharSet {
    fn has(&self, c: char, ctype: Ctype) -> bool {
        let rank = |c| range_rank(c, self.byte_order);
        self.ranges.iter().any(|&(a, b)| (rank(a)..=rank(b)).contains(&rank(c)))
            || self.classes.iter().any(|&(cl, neg)| class_has(cl, c, ctype) != neg)
    }
    fn matches(&self, c: char, ctype: Ctype, icase: bool, nlstop: bool) -> bool {
        let mut m = self.has(c, ctype);
        if !m && icase {
            let l = ctype.lower_char(c);
            if l != c {
                m = self.has(l, ctype);
            }
            if !m {
                let u = ctype.upper_char(c);
                if u != c {
                    m = self.has(u, ctype);
                }
            }
        }
        if self.neg {
            if nlstop && c == '\n' {
                false
            } else {
                !m
            }
        } else {
            m
        }
    }
}

// ---------------------------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AssertKind {
    Bol,
    Eol,
    StartStr,
    EndStr,
    WordStart,
    WordEnd,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Debug, Clone)]
enum Node {
    Empty,
    Char(char),
    Any,
    Set(Arc<CharSet>),
    Cat(Vec<Node>),
    Alt(Vec<Node>),
    Group(Box<Node>, usize),
    Repeat(Box<Node>, u32, Option<u32>, bool),
    Shortest(Box<Node>),
    /// `{m,m}`: the same count as `{m}`, but the atom then prefers the longest match.
    Longest(Box<Node>),
    Assert(AssertKind),
    Backref(usize),
    Look { ahead: bool, neg: bool, node: Box<Node> },
}

enum Esc {
    Ch(char),
    Cls(Class, bool),
    Assert(AssertKind),
    Backref(usize),
}


// ---------------------------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------------------------

const CACHE_SIZE: usize = 32;

thread_local! {
    static CACHE: RefCell<Vec<(String, u16, Regex)>> = const { RefCell::new(Vec::new()) };
}

/// Compile an ARE. Errors: 2201B `invalid regular expression: ...`.
// CONTRACT
pub fn compile(pattern: &str, flags: RegexFlags) -> Result<Regex> {
    let bits = flag_bits(&flags);
    let hit = CACHE.with(|c| {
        c.borrow().iter().find(|(p, b, _)| *b == bits && p == pattern).map(|(_, _, r)| r.clone())
    });
    if let Some(r) = hit {
        return Ok(r);
    }
    let prog = build(pattern, flags).map_err(compile_error)?;
    let re = Regex { pattern: pattern.to_string(), flags, prog: Arc::new(prog) };
    CACHE.with(|c| {
        let mut v = c.borrow_mut();
        if v.len() >= CACHE_SIZE {
            v.remove(0);
        }
        v.push((pattern.to_string(), bits, re.clone()));
    });
    Ok(re)
}

/// Decoded subject: chars plus the byte offset of each char boundary.
struct Subj<'a> {
    text: &'a str,
    raw: Option<Vec<u8>>,
    chars: Vec<char>,
    offs: Vec<usize>,
}

impl<'a> Subj<'a> {
    fn new(text: &'a str) -> Subj<'a> {
        if has_raw_bytes(text) {
            let raw = decode_raw_bytes(text).into_owned();
            let pairs = mb2wchar_with_offsets(UTF8, &raw).unwrap_or_default();
            let mut chars = Vec::with_capacity(pairs.len());
            let mut offs = Vec::with_capacity(pairs.len() + 1);
            for (w, off) in &pairs {
                offs.push(*off);
                chars.push(char::from_u32(*w).unwrap_or('\u{FFFD}'));
            }
            let end = pairs
                .last()
                .map_or(0, |&(_, off)| (off + announced_length(UTF8, &raw[off..])).min(raw.len()));
            offs.push(end);
            return Subj { text, raw: Some(raw), chars, offs };
        }
        let mut chars = Vec::with_capacity(text.len());
        let mut offs = Vec::with_capacity(text.len() + 1);
        for (b, ch) in text.char_indices() {
            offs.push(b);
            chars.push(ch);
        }
        offs.push(text.len());
        Subj { text, raw: None, chars, offs }
    }
    fn n(&self) -> usize {
        self.chars.len()
    }
    fn slice(&self, a: usize, b: usize) -> &'a str {
        &self.text[self.offs[a]..self.offs[b]]
    }
    fn slice_bytes(&self, a: usize, b: usize) -> &[u8] {
        match &self.raw {
            Some(raw) => &raw[self.offs[a]..self.offs[b]],
            None => &self.text.as_bytes()[self.offs[a]..self.offs[b]],
        }
    }
    fn slice_to_end_bytes(&self, a: usize) -> &[u8] {
        match &self.raw {
            Some(raw) => &raw[self.offs[a]..],
            None => &self.text.as_bytes()[self.offs[a]..],
        }
    }
    fn slice_text(&self, a: usize, b: usize) -> String {
        match &self.raw {
            Some(raw) => encode_raw_bytes(&raw[self.offs[a]..self.offs[b]]),
            None => self.text[self.offs[a]..self.offs[b]].to_string(),
        }
    }
}

/// First match at or after byte offset `start` (must be a char boundary), or None.
// CONTRACT
pub fn find_at(re: &Regex, subject: &str, start: usize) -> Result<Option<RegexMatch>> {
    let subj = Subj::new(subject);
    let from = subj.offs.partition_point(|&o| o < start);
    let slots = match exec_slots(&re.prog, &subj.chars, from, false)? {
        Some(s) => s,
        None => return Ok(None),
    };
    let b = |i: usize| subj.offs[i];
    let whole = (b(slots[0]), b(slots[1]));
    let mut groups = Vec::with_capacity(re.prog.ngroups);
    for g in 1..=re.prog.ngroups {
        let (x, y) = (slots[2 * g], slots[2 * g + 1]);
        groups.push(if x == UNSET || y == UNSET { None } else { Some((b(x), b(y))) });
    }
    Ok(Some(RegexMatch { whole, groups }))
}

/// True if `re` matches anywhere in `subject` (the `~` operator).
// CONTRACT
pub fn is_match(re: &Regex, subject: &str) -> Result<bool> {
    if has_raw_bytes(subject) {
        let subj = Subj::new(subject);
        return Ok(exec_slots(&re.prog, &subj.chars, 0, true)?.is_some());
    }
    let chars: Vec<char> = subject.chars().collect();
    Ok(exec_slots(&re.prog, &chars, 0, true)?.is_some())
}


/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    if proc.oid == 2074 {
        return Some(FuncImpl::Scalar(substring_similar));
    }
    let name = proc.prosrc;
    Some(match name {
        "textregexeq" | "nameregexeq" => FuncImpl::Scalar(textregexeq),
        "textregexne" | "nameregexne" => FuncImpl::Scalar(textregexne),
        "texticregexeq" | "nameicregexeq" => FuncImpl::Scalar(texticregexeq),
        "texticregexne" | "nameicregexne" => FuncImpl::Scalar(texticregexne),
        "textregexsubstr" => FuncImpl::Scalar(textregexsubstr),
        "textregexreplace_noopt"
        | "textregexreplace"
        | "textregexreplace_extended"
        | "textregexreplace_extended_no_flags"
        | "textregexreplace_extended_no_n" => FuncImpl::Scalar(regexp_replace),
        "regexp_match" | "regexp_match_no_flags" => FuncImpl::Scalar(regexp_match),
        "regexp_matches" | "regexp_matches_no_flags" => FuncImpl::Set(regexp_matches),
        "regexp_split_to_array" | "regexp_split_to_array_no_flags" => FuncImpl::Scalar(regexp_split_to_array),
        "regexp_split_to_table" | "regexp_split_to_table_no_flags" => FuncImpl::Set(regexp_split_to_table),
        "regexp_like" | "regexp_like_no_flags" => FuncImpl::Scalar(regexp_like),
        "regexp_count" | "regexp_count_no_start" | "regexp_count_no_flags" => FuncImpl::Scalar(regexp_count),
        "regexp_instr"
        | "regexp_instr_no_start"
        | "regexp_instr_no_n"
        | "regexp_instr_no_endoption"
        | "regexp_instr_no_flags"
        | "regexp_instr_no_subexpr" => FuncImpl::Scalar(regexp_instr),
        "regexp_substr"
        | "regexp_substr_no_start"
        | "regexp_substr_no_n"
        | "regexp_substr_no_flags"
        | "regexp_substr_no_subexpr" => FuncImpl::Scalar(regexp_substr),
        _ => return None,
    })
}

/// 0A000 for a Regex-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-17", format!("function {}", proc.name))
}

use self::regex_compile::{build, Program};
use self::regex_funcs::{
    regexp_count, regexp_instr, regexp_like, regexp_match, regexp_matches, regexp_replace,
    regexp_split_to_array, regexp_split_to_table, regexp_substr, substring_similar,
    texticregexeq, texticregexne, textregexeq, textregexne, textregexsubstr,
};
use self::regex_vm::{exec_slots, UNSET};

#[path = "regex_parser.rs"]
mod regex_parser;
#[path = "regex_compile.rs"]
mod regex_compile;
#[path = "regex_vm.rs"]
mod regex_vm;
#[path = "regex_funcs.rs"]
mod regex_funcs;
#[cfg(test)]
#[path = "regex_tests.rs"]
mod tests;
