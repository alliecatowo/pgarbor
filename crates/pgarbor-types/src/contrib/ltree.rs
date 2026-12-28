//! `ltree`: label paths (`a.b.c`), the path patterns `lquery`, and the label searches `ltxtquery`.

use super::{arg, array, boolean, comparison, int4, scalar, text, Output};
use crate::array::Array;
use crate::compare::{pg_hash_bytes, pg_hash_bytes_extended};
use crate::text::encoding::server_bytes;
use crate::datum::Datum;
use crate::text::funcs::simple_lower;
use pgarbor_common::{stack, PgError, Result, SqlState};
use std::cmp::Ordering;

const MAX_LEVELS: usize = 65535;
const MAX_LABEL_CHARS: usize = 1000;

fn is_label_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

fn syntax(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, message)
}

fn limit(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, message)
}

/// `at` counts characters from 1.
fn unexpected(what: &str, at: usize) -> PgError {
    syntax(format!("{what} syntax error at character {at}"))
}

fn unexpected_end(what: &str) -> PgError {
    syntax(format!("{what} syntax error")).with_detail("Unexpected end of input.")
}

fn check_label_length(chars: usize, at: usize) -> Result<()> {
    if chars <= MAX_LABEL_CHARS {
        return Ok(());
    }
    Err(PgError::new(SqlState::NAME_TOO_LONG, "label string is too long").with_detail(format!(
        "Label length is {chars}, must be at most {MAX_LABEL_CHARS}, at character {at}."
    )))
}

// ------------------------------------------------------------------------------------------- ltree

/// The labels of a path in canonical text.
fn labels(path: &str) -> Vec<&str> {
    if path.is_empty() { Vec::new() } else { path.split('.').collect() }
}

/// Check the text of a path; it is its own canonical form.
pub fn parse_ltree(s: &str) -> Result<String> {
    let levels = s.matches('.').count() + 1;
    if levels > MAX_LEVELS {
        return Err(limit(format!("number of ltree labels ({levels}) exceeds the maximum allowed ({MAX_LEVELS})")));
    }
    // Characters in the current label, and the number of the current character.
    let (mut chars, mut at) = (0, 1);
    for c in s.chars() {
        if is_label_char(c) {
            chars += 1;
        } else if c == '.' && chars > 0 {
            check_label_length(chars, at)?;
            chars = 0;
        } else {
            return Err(unexpected("ltree", at));
        }
        at += 1;
    }
    if chars == 0 && !s.is_empty() {
        return Err(unexpected_end("ltree"));
    }
    check_label_length(chars, at)?;
    Ok(s.to_string())
}

/// `ltree_compare`: label by label in byte order, then the shorter path first.
pub(super) fn compare(a: &str, b: &str) -> Ordering {
    labels(a).iter().map(|l| l.as_bytes()).cmp(labels(b).iter().map(|l| l.as_bytes()))
}

/// Bytes that order paths as [`compare`] does.
pub(super) fn sort_key(path: &str) -> Vec<u8> {
    // Labels are never empty and have no NUL or 0x01 bytes.
    let mut out = Vec::with_capacity(path.len() + 1);
    for label in labels(path) {
        out.extend_from_slice(label.as_bytes());
        out.push(0);
    }
    out
}

fn joined<S: AsRef<str>>(labels: &[S]) -> Result<Datum> {
    if labels.len() > MAX_LEVELS {
        return Err(limit(format!("number of ltree levels ({}) exceeds the maximum allowed ({MAX_LEVELS})", labels.len())));
    }
    Ok(Datum::Text(labels.iter().map(AsRef::as_ref).collect::<Vec<&str>>().join(".")))
}

/// Whether path `parent` is `child` or one of its ancestors.
fn is_ancestor(parent: &str, child: &str) -> bool {
    labels(child).starts_with(&labels(parent))
}

fn subltree(path: &str, start: i64, end: i64) -> Result<Datum> {
    let labels = labels(path);
    match (usize::try_from(start), usize::try_from(end)) {
        (Ok(start), Ok(end)) if start < labels.len() && start <= end => joined(&labels[start..end.min(labels.len())]),
        _ => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid positions")),
    }
}

fn subpath(path: &str, start: i32, len: Option<i32>) -> Result<Datum> {
    let levels = labels(path).len() as i64;
    let mut start = i64::from(start);
    // A start further back than the path is long wraps around once more.
    for _ in 0..2 {
        if start < 0 {
            start += levels;
        }
    }
    let end = match len.map(i64::from) {
        None => MAX_LEVELS as i64,
        Some(len) if len < 0 => levels + len,
        Some(len) => start + len,
    };
    subltree(path, start, end)
}

fn index(a: &str, b: &str, start: i32) -> i32 {
    let (a, b) = (labels(a), labels(b));
    let start = match usize::try_from(start) {
        Ok(start) => start,
        Err(_) => a.len().saturating_sub(start.unsigned_abs() as usize),
    };
    if a.is_empty() || b.is_empty() {
        return -1;
    }
    let found = (start..a.len()).find(|&i| a[i..].starts_with(&b));
    found.map_or(-1, |i| i as i32)
}

/// The longest path that is a proper ancestor of every given path; `None` when one is empty.
fn common_ancestor(paths: &[&str]) -> Result<Datum> {
    let Some((first, rest)) = paths.split_first() else { return Ok(Datum::Null) };
    if paths.iter().any(|p| p.is_empty()) {
        return Ok(Datum::Null);
    }
    let first = labels(first);
    let mut shared = first.len() - 1;
    for other in rest {
        let other = labels(other);
        let limit = shared.min(other.len() - 1);
        shared = first[..limit].iter().zip(&other).take_while(|(a, b)| a == b).count();
    }
    joined(&first[..shared])
}

fn hash(encoding: i32, path: &str) -> Result<i32> {
    labels(path).iter().try_fold(1u32, |h, label| {
        Ok(h.wrapping_mul(31).wrapping_add(pg_hash_bytes(&server_bytes(encoding, label))?))
    }).map(|h| h as i32)
}

fn hash_extended(encoding: i32, path: &str, seed: u64) -> Result<i64> {
    let labels = labels(path);
    if labels.is_empty() {
        return Ok(1u64.wrapping_add(seed) as i64);
    }
    labels.iter().try_fold(1u64, |h, label| {
        Ok(h.wrapping_mul(31).wrapping_add(pg_hash_bytes_extended(&server_bytes(encoding, label), seed)?))
    }).map(|h| h as i64)
}

// ------------------------------------------------------------------------------------ label matching

/// `%`, `@` and `*` after a label.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Flags {
    /// `%`: match the words between underscores.
    words: bool,
    /// `@`: ignore case.
    ignore_case: bool,
    /// `*`: match the beginning.
    prefix: bool,
}

impl Flags {
    fn set(&mut self, c: char) -> bool {
        match c {
            '%' => self.words = true,
            '@' => self.ignore_case = true,
            '*' => self.prefix = true,
            _ => return false,
        }
        true
    }

    fn any(self) -> bool {
        self != Flags::default()
    }

    fn write(self, out: &mut String) {
        for (set, c) in [(self.words, '%'), (self.ignore_case, '@'), (self.prefix, '*')] {
            if set {
                out.push(c);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Pattern {
    label: String,
    flags: Flags,
}

impl Pattern {
    fn write(&self, out: &mut String) {
        out.push_str(&self.label);
        self.flags.write(out);
    }

    fn same(&self, wanted: &str, label: &str) -> bool {
        let same = |wanted: &str, label: &str| if self.flags.prefix { label.starts_with(wanted) } else { label == wanted };
        if self.flags.ignore_case {
            let fold = |s: &str| s.chars().map(simple_lower).collect::<String>();
            same(&fold(wanted), &fold(label))
        } else {
            same(wanted, label)
        }
    }

    fn matches(&self, label: &str) -> bool {
        if !self.flags.words {
            return self.same(&self.label, label);
        }
        fn words(s: &str) -> impl Iterator<Item = &str> {
            s.split('_').filter(|w| !w.is_empty())
        }
        words(&self.label).all(|wanted| words(label).any(|word| self.same(wanted, word)))
    }
}

// ------------------------------------------------------------------------------------------ lquery

/// One level of an `lquery`.
#[derive(Clone, Debug, PartialEq)]
struct Level {
    /// Alternatives; none for `*`, which matches any label.
    patterns: Vec<Pattern>,
    negated: bool,
    /// How many path levels it matches.
    low: usize,
    high: usize,
    /// The counts were written.
    counted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lquery(Vec<Level>);

/// Reads the characters of an `lquery`, counting them from 1.
struct Reader<'a> {
    rest: std::str::Chars<'a>,
    at: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.rest.clone().next()
    }

    fn take(&mut self) -> Option<char> {
        let c = self.rest.next()?;
        self.at += 1;
        Some(c)
    }

    /// The error for whatever comes next.
    fn refuse(&self) -> PgError {
        if self.peek().is_some() { unexpected("lquery", self.at) } else { unexpected_end("lquery") }
    }

    /// Digits that name one of the limits of `{low,high}`.
    fn count(&mut self, which: &str) -> Result<Option<usize>> {
        let at = self.at;
        let mut n: Option<usize> = None;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
            n = Some(n.unwrap_or(0).saturating_mul(10).saturating_add(d as usize));
            self.take();
        }
        match n {
            Some(n) if n > MAX_LEVELS => Err(limit("lquery syntax error").with_detail(format!(
                "{which} limit ({n}) exceeds the maximum allowed ({MAX_LEVELS}), at character {at}."
            ))),
            _ => Ok(n),
        }
    }

    /// The rest of `{low,high}` after the brace.
    fn counts(&mut self) -> Result<(usize, usize)> {
        let low = self.count("Low")?;
        match (low, self.peek()) {
            (Some(n), Some('}')) => {
                self.take();
                return Ok((n, n));
            }
            (_, Some(',')) => {
                self.take();
            }
            _ => return Err(self.refuse()),
        }
        let low = low.unwrap_or(0);
        let at = self.at;
        let high = self.count("High")?;
        if let Some(high) = high.filter(|high| low > *high) {
            return Err(syntax("lquery syntax error")
                .with_detail(format!("Low limit ({low}) is greater than high limit ({high}), at character {at}.")));
        }
        if self.peek() != Some('}') {
            return Err(self.refuse());
        }
        self.take();
        Ok((low, high.unwrap_or(MAX_LEVELS)))
    }

    /// A label and its flags.
    fn pattern(&mut self) -> Result<Pattern> {
        let mut out = Pattern { label: String::new(), flags: Flags::default() };
        let mut chars = 0;
        while let Some(c) = self.peek() {
            if is_label_char(c) {
                // Nothing of the label may follow a flag.
                if out.flags.any() {
                    return Err(self.refuse());
                }
                out.label.push(c);
                chars += 1;
            } else if !out.flags.set(c) {
                break;
            }
            self.take();
        }
        if !matches!(self.peek(), None | Some('|' | '.' | '{')) {
            return Err(self.refuse());
        }
        if chars == 0 {
            return Err(unexpected("lquery", self.at).with_detail("Empty labels are not allowed."));
        }
        check_label_length(chars, self.at)?;
        Ok(out)
    }

    fn level(&mut self) -> Result<Level> {
        let mut level = Level { patterns: Vec::new(), negated: false, low: 1, high: 1, counted: false };
        match self.peek() {
            Some('*') => {
                self.take();
                (level.low, level.high) = (0, MAX_LEVELS);
            }
            Some(c) if c == '!' || is_label_char(c) => {
                if c == '!' {
                    level.negated = true;
                    self.take();
                }
                level.patterns.push(self.pattern()?);
                while self.peek() == Some('|') {
                    self.take();
                    if !self.peek().is_some_and(is_label_char) {
                        return Err(self.refuse());
                    }
                    level.patterns.push(self.pattern()?);
                }
            }
            _ => return Err(self.refuse()),
        }
        if self.peek() == Some('{') {
            self.take();
            (level.low, level.high) = self.counts()?;
            level.counted = true;
        }
        Ok(level)
    }
}

impl Level {
    fn matches(&self, label: &str) -> bool {
        self.patterns.is_empty() || self.patterns.iter().any(|p| p.matches(label)) != self.negated
    }

    fn write(&self, out: &mut String) {
        if self.patterns.is_empty() {
            out.push('*');
        }
        if self.negated {
            out.push('!');
        }
        for (i, p) in self.patterns.iter().enumerate() {
            if i > 0 {
                out.push('|');
            }
            p.write(out);
        }
        if !self.counted {
            return;
        }
        match (self.low, self.high) {
            (low, high) if low == high => out.push_str(&format!("{{{low}}}")),
            // The default of `*`.
            (0, MAX_LEVELS) if self.patterns.is_empty() => {}
            (0, MAX_LEVELS) => out.push_str("{,}"),
            (0, high) => out.push_str(&format!("{{,{high}}}")),
            (low, MAX_LEVELS) => out.push_str(&format!("{{{low},}}")),
            (low, high) => out.push_str(&format!("{{{low},{high}}}")),
        }
    }
}

impl Lquery {
    pub fn parse(s: &str) -> Result<Lquery> {
        let levels = s.matches('.').count() + 1;
        if levels > MAX_LEVELS {
            return Err(limit(format!("number of lquery items ({levels}) exceeds the maximum allowed ({MAX_LEVELS})")));
        }
        let mut reader = Reader { rest: s.chars(), at: 1 };
        let mut out = vec![reader.level()?];
        while reader.peek().is_some() {
            if reader.peek() != Some('.') {
                return Err(reader.refuse());
            }
            reader.take();
            out.push(reader.level()?);
        }
        Ok(Lquery(out))
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for (i, level) in self.0.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            level.write(&mut out);
        }
        out
    }

    /// Whether the whole path matches.
    fn matches(&self, path: &str) -> bool {
        let labels = labels(path);
        // `reached[i]`: the levels read so far can match exactly the first `i` labels.
        let mut reached = vec![false; labels.len() + 1];
        reached[0] = true;
        for level in &self.0 {
            let mut next = vec![false; labels.len() + 1];
            // How many labels before position `i` the level matches in a row.
            let mut run = 0;
            // The last reachable position at least `low` labels back: the range holds one if this one is in it.
            let mut last = None;
            let mut any = false;
            for i in 0..=labels.len() {
                run = if i > 0 && level.matches(labels[i - 1]) { run + 1 } else { 0 };
                if let Some(start) = i.checked_sub(level.low).filter(|&start| reached[start]) {
                    last = Some(start);
                }
                let most = level.high.min(run);
                next[i] = level.low <= most && last.is_some_and(|start| start >= i - most);
                any |= next[i];
            }
            if !any {
                return false;
            }
            reached = next;
        }
        reached[labels.len()]
    }
}

// --------------------------------------------------------------------------------------- ltxtquery

#[derive(Clone, Debug, PartialEq)]
enum Search {
    Label(Pattern),
    Not(Box<Search>),
    /// The terms of a chain, left to right. A chain in the first place is merged into the one around it,
    /// so a flat chain of any length is one level of the tree.
    And(Vec<Search>),
    Or(Vec<Search>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ltxtquery(Search);

struct SearchParser<'a> {
    rest: std::str::Chars<'a>,
    depth: usize,
    /// Bytes the operands read so far take in PostgreSQL's operand area.
    operand_bytes: usize,
}

impl SearchParser<'_> {
    /// Levels allowed where the stack cannot be measured (WebAssembly).
    const MAX_UNCHECKED_DEPTH: usize = 1000;

    fn peek(&self) -> Option<char> {
        self.rest.clone().next()
    }

    /// What may follow an operand: `&`, `|`, a closing parenthesis or the end.
    fn operator(&mut self) -> Result<Option<char>> {
        while self.peek() == Some(' ') {
            self.rest.next();
        }
        match self.peek() {
            Some(')') if self.depth == 0 => Err(syntax("syntax error")),
            None if self.depth > 0 => Err(syntax("syntax error")),
            c @ (None | Some('&' | '|' | ')')) => Ok(c),
            Some(_) => Err(syntax("syntax error")),
        }
    }

    fn any_of(&mut self) -> Result<Search> {
        let first = self.all_of()?;
        if self.operator()? != Some('|') {
            return Ok(first);
        }
        let mut terms = match first {
            Search::Or(terms) => terms,
            other => vec![other],
        };
        while self.operator()? == Some('|') {
            self.rest.next();
            terms.push(self.all_of()?);
        }
        Ok(Search::Or(terms))
    }

    fn all_of(&mut self) -> Result<Search> {
        let first = self.operand(0)?;
        if self.operator()? != Some('&') {
            return Ok(first);
        }
        let mut terms = match first {
            Search::And(terms) => terms,
            other => vec![other],
        };
        while self.operator()? == Some('&') {
            self.rest.next();
            terms.push(self.operand(0)?);
        }
        Ok(Search::And(terms))
    }

    fn operand(&mut self, negations: usize) -> Result<Search> {
        while self.peek().is_some_and(char::is_whitespace) {
            self.rest.next();
        }
        // Only the stack limits the nesting. A value is stored as its text, which parenthesises a long
        // OR chain once per term, and matching parses that text again.
        if cfg!(target_family = "wasm") && self.depth + negations > Self::MAX_UNCHECKED_DEPTH {
            return Err(stack::depth_error());
        }
        stack::check()?;
        match self.peek() {
            Some('!') => {
                self.rest.next();
                Ok(Search::Not(Box::new(self.operand(negations + 1)?)))
            }
            Some('(') => {
                self.rest.next();
                self.depth += 1;
                let inner = self.any_of()?;
                // `operator` accepted nothing but the closing parenthesis here.
                self.rest.next();
                self.depth -= 1;
                Ok(inner)
            }
            Some(c) if is_label_char(c) => self.label(),
            _ => Err(syntax("operand syntax error")),
        }
    }

    fn label(&mut self) -> Result<Search> {
        let mut out = Pattern { label: String::new(), flags: Flags::default() };
        while let Some(c) = self.peek() {
            if is_label_char(c) {
                if out.flags.any() {
                    return Err(syntax("modifiers syntax error"));
                }
                out.label.push(c);
            } else if !out.flags.set(c) {
                break;
            }
            self.rest.next();
        }
        if out.label.chars().count() > MAX_LABEL_CHARS {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "operand is too long"));
        }
        // PostgreSQL addresses each operand with 16 bits.
        if self.operand_bytes >= usize::from(u16::MAX) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "value is too big"));
        }
        self.operand_bytes += out.label.len() + 1;
        Ok(Search::Label(out))
    }
}

impl Search {
    fn matches(&self, labels: &[&str]) -> bool {
        match self {
            Search::Label(p) => labels.iter().any(|l| p.matches(l)),
            Search::Not(s) => !s.matches(labels),
            Search::And(terms) => terms.iter().all(|t| t.matches(labels)),
            Search::Or(terms) => terms.iter().any(|t| t.matches(labels)),
        }
    }

    /// `bare`: an OR needs no parentheses here.
    fn write(&self, out: &mut String, bare: bool) {
        match self {
            Search::Label(p) => p.write(out),
            Search::Not(s) => {
                out.push('!');
                let operator = !matches!(**s, Search::Label(_));
                if operator {
                    out.push_str("( ");
                }
                s.write(out, operator);
                if operator {
                    out.push_str(" )");
                }
            }
            Search::And(terms) => {
                for (i, term) in terms.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" & ");
                    }
                    term.write(out, false);
                }
            }
            // As PostgreSQL prints its left-deep tree: each `|` but a bare outermost one has parentheses.
            Search::Or(terms) => {
                let pairs = terms.len().saturating_sub(1);
                for _ in 0..pairs - usize::from(bare && pairs > 0) {
                    out.push_str("( ");
                }
                for (i, term) in terms.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" | ");
                    }
                    term.write(out, false);
                    if i > 0 && !(bare && i == pairs) {
                        out.push_str(" )");
                    }
                }
            }
        }
    }
}

impl Ltxtquery {
    pub fn parse(s: &str) -> Result<Ltxtquery> {
        let mut parser = SearchParser { rest: s.chars(), depth: 0, operand_bytes: 0 };
        parser.any_of().map(Ltxtquery)
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.0.write(&mut out, true);
        out
    }

    fn matches(&self, path: &str) -> bool {
        self.0.matches(&labels(path))
    }
}

// --------------------------------------------------------------------------------------- functions

/// The elements of an array argument, which must be a flat list without NULLs.
fn elements(a: &Array) -> Result<Vec<&str>> {
    if a.dims.len() > 1 {
        return Err(PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "array must be one-dimensional"));
    }
    let null = || PgError::new(SqlState(*b"22004"), "array must not contain nulls");
    a.items.iter().map(|d| d.as_str().ok_or_else(null)).collect()
}

/// The two operands of an operator whose arguments are written in either order.
fn operands<'a>(args: &'a [Datum], swapped: bool) -> Result<(&'a Datum, &'a Datum)> {
    let (a, b) = (arg(args, 0)?, arg(args, 1)?);
    Ok(if swapped { (b, a) } else { (a, b) })
}

fn str_of(d: &Datum) -> Result<&str> {
    d.as_str().ok_or_else(|| PgError::internal("ltree function argument is not text"))
}

/// The first path among `paths` that satisfies `test`.
fn find<'a>(paths: &'a Datum, mut test: impl FnMut(&str) -> bool) -> Result<Option<&'a str>> {
    let paths = paths.as_array().ok_or_else(|| PgError::internal("ltree function argument is not an array"))?;
    Ok(elements(paths)?.into_iter().find(|p| test(p)))
}

pub(super) fn call(encoding: i32, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let swapped = matches!(
        symbol,
        "ltq_rregex" | "lt_q_rregex" | "ltxtq_rexec" | "_ltq_rregex" | "_lt_q_rregex" | "_ltxtq_rexec" | "_ltree_r_isparent" | "_ltree_r_risparent"
    );
    let found = |path: Option<&str>| match symbol.contains("_extract_") {
        true => scalar(path.map_or(Datum::Null, Datum::text)),
        false => boolean(path.is_some()),
    };
    match symbol {
        "ltree_isparent" => boolean(is_ancestor(text(args, 0)?, text(args, 1)?)),
        "ltree_risparent" => boolean(is_ancestor(text(args, 1)?, text(args, 0)?)),
        "subltree" => subltree(text(args, 0)?, int4(args, 1)?.into(), int4(args, 2)?.into()).and_then(scalar),
        "subpath" => {
            let len = if args.len() > 2 { Some(int4(args, 2)?) } else { None };
            subpath(text(args, 0)?, int4(args, 1)?, len).and_then(scalar)
        }
        "ltree_index" => {
            let start = if args.len() > 2 { int4(args, 2)? } else { 0 };
            scalar(Datum::Int4(index(text(args, 0)?, text(args, 1)?, start)))
        }
        "nlevel" => scalar(Datum::Int4(labels(text(args, 0)?).len() as i32)),
        "ltree_addltree" => joined(&[labels(text(args, 0)?), labels(text(args, 1)?)].concat()).and_then(scalar),
        "ltree_addtext" | "ltree_textadd" => {
            let (path, written) = if symbol == "ltree_addtext" { (0, 1) } else { (1, 0) };
            let written = parse_ltree(text(args, written)?)?;
            let path = labels(text(args, path)?);
            let both = if symbol == "ltree_addtext" { [path, labels(&written)] } else { [labels(&written), path] };
            joined(&both.concat()).and_then(scalar)
        }
        "lca" => {
            let paths: Vec<&str> = (0..args.len()).map(|i| text(args, i)).collect::<Result<_>>()?;
            common_ancestor(&paths).and_then(scalar)
        }
        "_lca" => common_ancestor(&elements(array(args, 0)?)?).and_then(scalar),
        "ltree2text" => scalar(arg(args, 0)?.clone()),
        "text2ltree" => scalar(Datum::Text(parse_ltree(text(args, 0)?)?)),
        "hash_ltree" => scalar(Datum::Int4(hash(encoding, text(args, 0)?)?)),
        "hash_ltree_extended" => match arg(args, 1)? {
            Datum::Int8(seed) => scalar(Datum::Int8(hash_extended(encoding, text(args, 0)?, *seed as u64)?)),
            _ => Err(PgError::internal("hash seed is not int8")),
        },
        "ltq_regex" | "ltq_rregex" => {
            let (path, query) = operands(args, swapped)?;
            boolean(Lquery::parse(str_of(query)?)?.matches(str_of(path)?))
        }
        "lt_q_regex" | "lt_q_rregex" => {
            let (path, queries) = operands(args, swapped)?;
            let queries = queries.as_array().ok_or_else(|| PgError::internal("lquery[] argument is not an array"))?;
            for query in elements(queries)? {
                if Lquery::parse(query)?.matches(str_of(path)?) {
                    return boolean(true);
                }
            }
            boolean(false)
        }
        "ltxtq_exec" | "ltxtq_rexec" => {
            let (path, query) = operands(args, swapped)?;
            boolean(Ltxtquery::parse(str_of(query)?)?.matches(str_of(path)?))
        }
        "_ltree_isparent" | "_ltree_r_isparent" | "_ltree_extract_isparent" => {
            let (paths, path) = operands(args, swapped)?;
            let path = str_of(path)?;
            found(find(paths, |p| is_ancestor(p, path))?)
        }
        "_ltree_risparent" | "_ltree_r_risparent" | "_ltree_extract_risparent" => {
            let (paths, path) = operands(args, swapped)?;
            let path = str_of(path)?;
            found(find(paths, |p| is_ancestor(path, p))?)
        }
        "_ltq_regex" | "_ltq_rregex" | "_ltq_extract_regex" => {
            let (paths, query) = operands(args, swapped)?;
            let query = Lquery::parse(str_of(query)?)?;
            found(find(paths, |p| query.matches(p))?)
        }
        "_lt_q_regex" | "_lt_q_rregex" => {
            let (paths, queries) = operands(args, swapped)?;
            let queries = queries.as_array().ok_or_else(|| PgError::internal("lquery[] argument is not an array"))?;
            for query in elements(queries)? {
                let query = Lquery::parse(query)?;
                if find(paths, |p| query.matches(p))?.is_some() {
                    return boolean(true);
                }
            }
            boolean(false)
        }
        "_ltxtq_exec" | "_ltxtq_rexec" | "_ltxtq_extract_exec" => {
            let (paths, query) = operands(args, swapped)?;
            let query = Ltxtquery::parse(str_of(query)?)?;
            found(find(paths, |p| query.matches(p))?)
        }
        _ => match symbol.strip_prefix("ltree_") {
            Some(suffix) if args.len() == 2 && arg(args, 0)?.as_str().is_some() => {
                Ok(comparison(suffix, compare(text(args, 0)?, text(args, 1)?)))
            }
            _ => Ok(None),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lquery(s: &str) -> String {
        Lquery::parse(s).expect("parses").to_text()
    }

    fn message(e: PgError) -> String {
        format!("{}|{}", e.message, e.detail.as_deref().unwrap_or_default())
    }

    #[test]
    fn path_syntax() {
        assert!(parse_ltree("a.b-c.d_e").is_ok() && parse_ltree("").is_ok());
        assert_eq!(message(parse_ltree("a..b").unwrap_err()), "ltree syntax error at character 3|");
        assert_eq!(message(parse_ltree("a.").unwrap_err()), "ltree syntax error|Unexpected end of input.");
    }

    #[test]
    fn repetition_ranges() {
        let matches = |query: &str, path: &str| Lquery::parse(query).expect("parses").matches(path);
        for (query, path, wanted) in [
            ("a.*{1,2}.b", "a.x.b", true),
            ("a.*{1,2}.b", "a.b", false),
            ("a.*{1,2}.b", "a.x.x.x.b", false),
            ("*.a{2,3}.b", "a.x.a.a.b", true),
            ("*.a{2,3}.b", "a.a.x.a.b", false),
        ] {
            assert_eq!(matches(query, path), wanted, "{query} {path}");
        }
        // The longest path: each level takes time in proportion to it, not to its square.
        let long = vec!["a"; MAX_LEVELS].join(".");
        assert!(!matches("z.*", &long));
        assert!(matches("a.*", &long) && matches("*.a", &long) && !matches("a.*.z", &long));
    }

    #[test]
    fn query_text() {
        assert_eq!(lquery("a.*{2,5}.!b|c@*%.d{,3}.e{1,}.*{,}.*{0}.*.*{3}"), "a.*{2,5}.!b|c%@*.d{,3}.e{1,}.*.*{0}.*.*{3}");
        assert_eq!(lquery("a{,}"), "a{,}");
        for (query, wanted) in [
            ("", "lquery syntax error|Unexpected end of input."),
            ("a.*{5,2}", "lquery syntax error|Low limit (5) is greater than high limit (2), at character 7."),
            ("a.*{1,70000}", "lquery syntax error|High limit (70000) exceeds the maximum allowed (65535), at character 7."),
            ("a|", "lquery syntax error|Unexpected end of input."),
            ("!", "lquery syntax error at character 2|Empty labels are not allowed."),
            ("!!a", "lquery syntax error at character 2|"),
            ("a@b", "lquery syntax error at character 3|"),
            ("a.*{x}", "lquery syntax error at character 5|"),
            ("a{1,2,3}", "lquery syntax error at character 6|"),
        ] {
            assert_eq!(message(Lquery::parse(query).unwrap_err()), wanted, "{query}");
        }
    }

    #[test]
    fn query_matching() {
        for (path, query, wanted) in [
            ("a.b.c", "a.!b.c", false),
            ("a.b.c", "*.!d{2}", true),
            ("a.b.c", "!b.*", true),
            ("a.a.a", "a{2}", false),
            ("a.a.a", "a{2,}", true),
            ("foo_barbaz", "foo_bar%", false),
            ("foo_barbaz", "foo_bar%*", true),
            ("Top.Science_Fiction.x", "top@.sci@%.*", false),
        ] {
            assert_eq!(Lquery::parse(query).unwrap().matches(path), wanted, "{path} ~ {query}");
        }
    }

    /// The longest chains PostgreSQL 18.6 accepts, with the lengths it prints for 5000 terms.
    #[test]
    fn long_flat_search_chains_need_no_deep_stack() {
        let small = std::thread::Builder::new().stack_size(1 << 20).spawn(|| {
            for (operator, length) in [("&", 19997), ("|", 39989)] {
                let chain = |terms: usize| format!("a{}", format!("{operator}a").repeat(terms - 1));
                assert_eq!(Ltxtquery::parse(&chain(5000)).unwrap().to_text().len(), length);
                let query = Ltxtquery::parse(&chain(32768)).unwrap();
                assert!(query.matches("a"));
                assert!(!query.matches("b"));
                assert_eq!(query.clone(), query);
                assert!(!query.to_text().is_empty());
                assert_eq!(Ltxtquery::parse(&chain(32769)).unwrap_err().message, "value is too big");
            }
        });
        small.expect("thread").join().expect("no overflow");
    }

    #[test]
    fn search_text() {
        for (query, wanted) in [
            ("a & b|!(c@ | d*%)", "a & b | !( c@ | d%* )"),
            ("!a & !!b", "!a & !( !b )"),
            ("a|b&c|d", "( a | b & c ) | d"),
            ("!(a&b)", "!( a & b )"),
            ("a|b|c", "( a | b ) | c"),
            ("(a|b)|c|(d|e)", "( ( a | b ) | c ) | ( d | e )"),
            ("a|(b|c)", "a | ( b | c )"),
            ("(a&b)&c&(d&e)", "a & b & c & d & e"),
            ("!(a|b|c)&d|e&f&g", "!( ( a | b ) | c ) & d | e & f & g"),
            ("((a|b))|(c)|d", "( ( a | b ) | c ) | d"),
        ] {
            assert_eq!(Ltxtquery::parse(query).unwrap().to_text(), wanted);
        }
        assert_eq!(Ltxtquery::parse("(a").unwrap_err().message, "syntax error");
        assert_eq!(Ltxtquery::parse("a &").unwrap_err().message, "operand syntax error");
        assert_eq!(Ltxtquery::parse("a@b").unwrap_err().message, "modifiers syntax error");
    }

    #[test]
    fn sort_keys_order_like_the_comparison() {
        let paths = ["", "a", "a.b", "a.b.c", "a.c", "ab", "a-b", "b"];
        for a in paths {
            for b in paths {
                assert_eq!(sort_key(a).cmp(&sort_key(b)), compare(a, b), "{a} {b}");
            }
        }
    }
}
