//! `ts_headline`: the excerpt of a document that shows the query matches.
use crate::tslex::{self, parser as p};
use super::build::{analyzer, oversized};
use super::config::ConfigDef;
use super::matching::{evaluate, phrase, Matches, Source, Tri};
use super::query::{Node, Operand, TsQuery};
use super::TsResult;
use crate::context::FuncCtx;
use std::rc::Rc;
use pgarbor_common::{PgError, SqlState};

pub struct Options {
    pub max_words: i32,
    pub min_words: i32,
    pub short_word: i32,
    pub max_fragments: i32,
    pub highlight_all: bool,
    pub start_sel: String,
    pub stop_sel: String,
    pub delimiter: String,
}

/// Split `name = value, ...`, where a value may be double or single quoted.
fn option_list(input: &str) -> TsResult<Vec<(String, String)>> {
    let fail = || {
        PgError::new(SqlState::SYNTAX_ERROR, format!("invalid parameter list format: \"{input}\""))
    };
    let mut out = Vec::new();
    let mut chars = input.chars().peekable();
    loop {
        while chars.next_if(|c| super::is_space(*c) || *c == ',').is_some() {}
        if chars.peek().is_none() {
            return Ok(out);
        }
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| !super::is_space(*c) && *c != '=' && *c != ',') {
            name.push(c);
        }
        while chars.next_if(|c| super::is_space(*c)).is_some() {}
        if name.is_empty() || chars.next() != Some('=') {
            return Err(fail());
        }
        while chars.next_if(|c| super::is_space(*c)).is_some() {}
        let mut value = String::new();
        if let Some(quote) = chars.next_if(|c| *c == '"' || *c == '\'') {
            loop {
                match chars.next() {
                    None => return Err(fail()),
                    Some('\\') if quote == '\'' => value.push(chars.next().ok_or_else(fail)?),
                    Some(c) if c == quote => {
                        if chars.next_if_eq(&quote).is_none() {
                            break;
                        }
                        value.push(quote);
                    }
                    Some(c) => value.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !super::is_space(*c) && *c != ',') {
                value.push(c);
            }
            if value.is_empty() {
                return Err(fail());
            }
        }
        out.push((name, value));
    }
}

impl Options {
    pub fn parse(text: &str) -> TsResult<Options> {
        let mut o = Options {
            max_words: 35,
            min_words: 15,
            short_word: 3,
            max_fragments: 0,
            highlight_all: false,
            start_sel: "<b>".into(),
            stop_sel: "</b>".into(),
            delimiter: " ... ".into(),
        };
        let number = |v: &str| {
            v.trim().parse::<i32>().map_err(|_| crate::io::invalid_input_syntax("integer", v))
        };
        for (name, value) in option_list(text)? {
            match name.to_ascii_lowercase().as_str() {
                "maxwords" => o.max_words = number(&value)?,
                "minwords" => o.min_words = number(&value)?,
                "shortword" => o.short_word = number(&value)?,
                "maxfragments" => o.max_fragments = number(&value)?,
                "startsel" => o.start_sel = value,
                "stopsel" => o.stop_sel = value,
                "fragmentdelimiter" => o.delimiter = value,
                "highlightall" => {
                    o.highlight_all = ["1", "on", "true", "t", "y", "yes"]
                        .iter()
                        .any(|t| value.eq_ignore_ascii_case(t));
                }
                _ => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("unrecognized headline parameter: \"{name}\""),
                    ))
                }
            }
        }
        if !o.highlight_all {
            let fail = |m: &str| Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, m));
            if o.min_words >= o.max_words {
                return fail("MinWords must be less than MaxWords");
            }
            if o.min_words <= 0 {
                return fail("MinWords must be positive");
            }
            if o.short_word < 0 {
                return fail("ShortWord must be >= 0");
            }
            if o.max_fragments < 0 {
                return fail("MaxFragments must be >= 0");
            }
        }
        for (name, value) in [("StartSel", &o.start_sel), ("StopSel", &o.stop_sel), ("FragmentDelimiter", &o.delimiter)] {
            if value.len() > i16::MAX as usize {
                let msg = format!("value for \"{name}\" is too long");
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg));
            }
        }
        Ok(o)
    }
}

/// One token of the document. A token matching several operands is followed by `repeated` copies.
#[derive(Clone)]
struct Word<'a> {
    text: &'a str,
    kind: u8,
    position: i32,
    item: Option<usize>,
    repeated: bool,
    selected: bool,
    shown: bool,
    replace: bool,
    skip: bool,
}

fn document<'a>(
    ctx: &FuncCtx,
    config: &ConfigDef,
    operands: &[&Operand],
    text: &'a str,
) -> TsResult<Vec<Word<'a>>> {
    let mut out: Vec<Word> = Vec::new();
    let mut position = 0i32;
    let analyzer = analyzer(ctx, config)?;
    if !config.headline {
        let message = "text search parser does not support headline creation";
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, message).into());
    }
    let (mut mapped, mut places) = (Vec::new(), Vec::new());
    for token in p::parse(text)? {
        if oversized(ctx, token.text) {
            continue;
        }
        let word = Word {
            text: token.text,
            kind: token.kind,
            position: 0,
            item: None,
            repeated: false,
            selected: false,
            shown: false,
            replace: false,
            skip: false,
        };
        if analyzer.maps(token.kind) {
            mapped.push(tslex::Token { kind: token.kind, text: token.text });
            places.push(out.len());
        }
        out.push(word);
    }
    // Every token a dictionary consumed, including the unmapped ones in between, is marked with
    // each lexeme. A token matching several operands is repeated once per operand.
    let mut copies: Vec<(usize, Word)> = Vec::new();
    let mut index = 0;
    while index < mapped.len() {
        let (used, found) = analyzer.lexize_at(&mapped[index..]);
        let consumed = places[index]..=places[index + used - 1];
        index += used;
        let Some(lexemes) = found else { continue };
        position = position.saturating_add(1);
        for place in consumed {
            let mut at = position;
            let mut copied: Option<usize> = None;
            for lexeme in &lexemes {
                if lexeme.add_position {
                    at = at.saturating_add(1);
                }
                // As in PostgreSQL's `hlfinditem`, each lexeme moves the token's latest entry to
                // its position, whether it matches an operand or not.
                let word = match copied {
                    Some(k) => &mut copies[k].1,
                    None => &mut out[place],
                };
                word.position = at;
                let word = word.clone();
                let mut taken = word.item.is_some();
                for (i, operand) in operands.iter().enumerate() {
                    let found = if operand.prefix {
                        lexeme.text.starts_with(&operand.word)
                    } else {
                        lexeme.text == operand.word
                    };
                    if !found {
                        continue;
                    }
                    if taken {
                        copied = Some(copies.len());
                        copies.push((place, Word { item: Some(i), repeated: true, ..word.clone() }));
                    } else {
                        taken = true;
                        match copied {
                            Some(k) => copies[k].1.item = Some(i),
                            None => out[place].item = Some(i),
                        }
                    }
                }
            }
        }
        for lexeme in &lexemes {
            if lexeme.add_position {
                position = position.saturating_add(1);
            }
        }
    }
    // Each copy follows its own token.
    let mut marked: Vec<Word> = Vec::with_capacity(out.len() + copies.len());
    let mut copies = copies.into_iter().peekable();
    for (place, word) in out.into_iter().enumerate() {
        marked.push(word);
        while let Some((_, copy)) = copies.next_if(|c| c.0 == place) {
            marked.push(copy);
        }
    }
    Ok(marked)
}

struct Span<'w, 'a, 'q> {
    words: &'w [Word<'a>],
    operands: &'q [&'q Operand],
}

impl Source for Span<'_, '_, '_> {
    fn lookup(&self, operand: &Operand, positions: Option<&mut Vec<i32>>) -> Tri {
        let index = self.operands.iter().position(|o| std::ptr::eq(*o, operand));
        let mut found = self.words.iter().filter(|w| w.item.is_some() && w.item == index).peekable();
        if found.peek().is_none() {
            return Tri::No;
        }
        if let Some(out) = positions {
            out.extend(found.map(|w| w.position));
            out.sort_unstable();
            out.dedup();
        }
        Tri::Yes
    }
}

/// Room for the match lists of a query, counted in lists plus positions.
const MAX_LOCATION_ENTRIES: usize = 1 << 22;

/// The match lists a cover must each hit, as PostgreSQL's `TS_execute_locations` builds them:
/// AND concatenates the lists of its sides, OR merges every pair of them, so that
/// `(a & b) | c` becomes `(a | c) & (b | c)`. `None` when the node does not match.
fn locations(root: &Node, source: &Span) -> TsResult<Option<Vec<Rc<Matches>>>> {
    // A chain of `&` or `|` is a deep tree, so this keeps its own stack instead of recursing.
    let mut work = vec![(root, false)];
    let mut done: Vec<Option<Vec<Rc<Matches>>>> = Vec::new();
    while let Some((node, ready)) = work.pop() {
        let found = match node {
            Node::Val(_) | Node::Phrase(..) => {
                let mut found = Matches::default();
                if phrase(node, source, &mut found) != Tri::Yes {
                    None
                } else {
                    Some(if found.negated { Vec::new() } else { vec![Rc::new(found)] })
                }
            }
            Node::Not(a) if !ready => {
                work.extend([(node, true), (&**a, false)]);
                continue;
            }
            Node::And(a, b) | Node::Or(a, b) if !ready => {
                work.extend([(node, true), (&**b, false), (&**a, false)]);
                continue;
            }
            Node::Not(_) => done.pop().flatten().is_none().then(Vec::new),
            Node::And(..) => {
                let right = done.pop().flatten();
                let left = done.pop().flatten();
                left.zip(right).map(|(mut left, right)| {
                    left.extend(right);
                    left
                })
            }
            Node::Or(..) => {
                let right = done.pop().flatten();
                let left = done.pop().flatten();
                merge_alternatives(left, right)?
            }
        };
        done.push(found);
    }
    Ok(done.pop().flatten())
}

/// The match lists of an OR of the two sides.
fn merge_alternatives(
    left: Option<Vec<Rc<Matches>>>,
    right: Option<Vec<Rc<Matches>>>,
) -> TsResult<Option<Vec<Rc<Matches>>>> {
    if left.is_none() && right.is_none() {
        return Ok(None);
    }
    let (left, right) = (left.unwrap_or_default(), right.unwrap_or_default());
    if left.is_empty() {
        return Ok(Some(right));
    }
    if right.is_empty() {
        return Ok(Some(left));
    }
    let entries = |side: &[Rc<Matches>]| side.iter().map(|m| m.positions.len()).sum::<usize>();
    let size = left
        .len()
        .saturating_mul(right.len())
        .saturating_add(left.len().saturating_mul(entries(&right)))
        .saturating_add(right.len().saturating_mul(entries(&left)));
    if size > MAX_LOCATION_ENTRIES {
        return Err(super::too_long("too many headline match alternatives".into()));
    }
    let mut out = Vec::with_capacity(left.len() * right.len());
    for l in &left {
        for r in &right {
            let mut positions = [l.positions.as_slice(), r.positions.as_slice()].concat();
            positions.sort_unstable();
            positions.dedup();
            out.push(Rc::new(Matches { positions, width: l.width.max(r.width), negated: false }));
        }
    }
    Ok(Some(out))
}

struct Headline<'w, 'a, 'q> {
    words: &'w mut Vec<Word<'a>>,
    operands: &'q [&'q Operand],
    root: &'q Node,
    options: &'q Options,
}

fn non_word(kind: u8) -> bool {
    matches!(kind, p::SPACE | p::TAG | p::URL | p::NUMHWORD | p::ASCIIHWORD | p::HWORD)
}

fn no_end(kind: u8) -> bool {
    non_word(kind)
        || matches!(
            kind,
            p::SFLOAT | p::VERSION | p::DECIMAL | p::SIGNEDINT | p::UNSIGNEDINT | p::PROTOCOL | p::ENTITY
        )
}

impl Headline<'_, '_, '_> {
    fn interesting(&self, i: usize) -> bool {
        self.words[i].item.is_some() && !self.words[i].repeated
    }
    fn short(&self, i: usize) -> bool {
        self.words[i].text.len() as i64 <= i64::from(self.options.short_word)
    }
    fn bad_end(&self, i: usize) -> bool {
        (no_end(self.words[i].kind) || self.short(i)) && !self.interesting(i)
    }
    fn counted(&self, i: usize) -> i32 {
        i32::from(!non_word(self.words[i].kind))
    }

    /// The next shortest word range matching the query, at or after lexeme position `next`.
    fn cover(&self, terms: &[Rc<Matches>], next: &mut i32) -> Option<(usize, usize)> {
        let mut from = *next;
        loop {
            let mut last = -1;
            for term in terms {
                last = last.max(*term.positions.iter().find(|p| **p >= from)?);
            }
            if last < 0 {
                return None;
            }
            let mut first = i32::MAX - 1;
            for term in terms {
                let start =
                    term.positions.iter().rev().map(|p| p - term.width).find(|s| *s <= last).unwrap_or(-1);
                first = first.min(start);
            }
            first = first.max(from);
            if first <= last {
                let mut range: Option<(usize, usize)> = None;
                for (i, w) in self.words.iter().enumerate() {
                    if w.item.is_none() || w.position < first {
                        continue;
                    }
                    if w.position > last {
                        break;
                    }
                    range = Some((range.map_or(i, |r| r.0), i));
                }
                let limit = i64::from(self.options.max_words).saturating_mul(10).max(100);
                if let Some((b, e)) = range.filter(|(b, e)| ((e - b + 1) as i64) <= limit) {
                    let span = Span { words: &self.words[b..=e], operands: self.operands };
                    if evaluate(self.root, &span) != Tri::No {
                        *next = first + 1;
                        return Some((b, e));
                    }
                }
            }
            from = first + 1;
        }
    }

    fn mark(&mut self, from: usize, to: usize) {
        let all = self.options.highlight_all;
        for w in self.words.iter_mut().take(to + 1).skip(from) {
            if w.item.is_some() {
                w.selected = true;
            }
            if all {
                w.skip |= matches!(w.kind, p::URL | p::NUMHWORD | p::ASCIIHWORD | p::HWORD);
            } else if w.kind == p::TAG {
                w.replace = true;
            } else if matches!(w.kind, p::URL | p::NUMHWORD | p::ASCIIHWORD | p::HWORD) {
                w.skip = true;
            }
            w.shown = !w.repeated;
        }
    }

    /// The first `min_words` words, when nothing better exists.
    fn leading(&self) -> usize {
        let (mut length, mut end) = (0, 0);
        let mut i = 0;
        while i < self.words.len() && length < self.options.min_words {
            length += self.counted(i);
            end = i;
            i += 1;
        }
        end
    }

    fn select_one(&mut self, terms: &[Rc<Matches>]) {
        let count = self.words.len();
        let (min_words, max_words) = (self.options.min_words, self.options.max_words);
        // (begin, end, interesting words, includes the whole cover)
        let mut best: Option<(usize, usize, i32, bool)> = None;
        let mut next = 0;
        while let Some((p, q)) = self.cover(terms, &mut next) {
            let (mut length, mut score) = (0, 0);
            let (mut begin, mut end) = (p, p);
            let mut i = p;
            while i <= q && length < max_words {
                length += self.counted(i);
                score += i32::from(self.interesting(i));
                end = i;
                i += 1;
            }
            if length < max_words {
                // Extend to the right to a good stopping point, then to the left.
                let mut i = i - 1;
                while i < count && length < max_words {
                    if i > q {
                        length += self.counted(i);
                        score += i32::from(self.interesting(i));
                    }
                    end = i;
                    if !self.bad_end(i) && length >= min_words {
                        break;
                    }
                    i += 1;
                }
                if length < min_words {
                    begin = 0;
                    for i in (0..p).rev() {
                        length += self.counted(i);
                        score += i32::from(self.interesting(i));
                        if length >= max_words || (!self.bad_end(i) && length >= min_words) {
                            begin = i;
                            break;
                        }
                    }
                }
            } else {
                let mut i = i.min(q);
                while length > min_words && self.bad_end(i) && i > 0 {
                    length -= self.counted(i);
                    score -= i32::from(self.interesting(i));
                    end = i - 1;
                    i -= 1;
                }
            }
            let covers = begin <= p && end >= q;
            let better = match best {
                None => true,
                Some((_, best_end, best_score, best_covers)) => {
                    (covers, score) > (best_covers, best_score)
                        || ((covers, score) == (best_covers, best_score)
                            && !self.bad_end(end)
                            && self.bad_end(best_end))
                }
            };
            if better {
                best = Some((begin, end, score, covers));
            }
        }
        let (begin, end) = best.map_or_else(|| (0, self.leading()), |b| (b.0, b.1));
        self.mark(begin, end);
    }

    fn select_fragments(&mut self, terms: &[Rc<Matches>]) {
        let max_words = self.options.max_words;
        struct Fragment {
            start: usize,
            end: usize,
            length: i32,
            score: i32,
            done: bool,
        }
        let mut found: Vec<Fragment> = Vec::new();
        let mut next = 0;
        while let Some((p, q)) = self.cover(terms, &mut next) {
            // Cut a long cover into pieces that begin and end at matching words.
            let mut start = p;
            while start <= q {
                while start < q && !self.interesting(start) {
                    start += 1;
                }
                let (mut length, mut score) = (0, 0);
                let mut i = start;
                while i <= q && length < max_words {
                    length += self.counted(i);
                    score += i32::from(self.interesting(i));
                    i += 1;
                }
                let mut end = q;
                if q > i {
                    end = i;
                    while end > start && !self.interesting(end) {
                        length -= self.counted(end);
                        end -= 1;
                    }
                }
                found.push(Fragment { start, end, length, score, done: false });
                start = end + 1;
            }
        }
        let mut chosen = 0;
        while chosen < self.options.max_fragments {
            let mut pick: Option<usize> = None;
            for (i, f) in found.iter().enumerate() {
                let beats = pick.is_none_or(|j| {
                    f.score > found[j].score || (f.score == found[j].score && f.length < found[j].length)
                });
                if !f.done && f.score > 0 && beats {
                    pick = Some(i);
                }
            }
            let Some(pick) = pick else { break };
            let (mut start, mut end, mut length) = (found[pick].start, found[pick].end, found[pick].length);
            found[pick].done = true;
            if length < max_words {
                // Stretch both sides, keeping off the words other fragments already show.
                let stretch = (max_words - length) / 2;
                let mut marker = start;
                let mut added = 0;
                let mut i = start;
                while i > 0 && added < stretch && !self.words[i - 1].shown {
                    i -= 1;
                    length += self.counted(i);
                    added += self.counted(i);
                    marker = i;
                }
                i = marker;
                while i < start && (no_end(self.words[i].kind) || self.short(i)) {
                    length -= self.counted(i);
                    i += 1;
                }
                start = i;
                let mut marker = end;
                let mut i = end + 1;
                while i < self.words.len() && length < max_words && !self.words[i].shown {
                    length += self.counted(i);
                    marker = i;
                    i += 1;
                }
                i = marker;
                while i > end && (no_end(self.words[i].kind) || self.short(i)) {
                    i -= 1;
                }
                end = i;
            }
            self.mark(start, end);
            chosen += 1;
            for f in &mut found {
                if (f.start >= start && f.start <= end)
                    || (f.end >= start && f.end <= end)
                    || (f.start < start && f.end > end)
                {
                    f.done = true;
                }
            }
        }
        if chosen == 0 {
            let end = self.leading();
            self.mark(0, end);
        }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        let mut inside = false;
        let mut fragments = 0;
        let words: Vec<&Word> = self.words.iter().filter(|w| !w.repeated).collect();
        for w in words.iter() {
            if !w.shown {
                inside = false;
                continue;
            }
            if !inside {
                inside = true;
                fragments += 1;
                if fragments > 1 {
                    out.push_str(&self.options.delimiter);
                }
            }
            if w.replace {
                out.push(' ');
            } else if !w.skip {
                if w.selected {
                    out.push_str(&self.options.start_sel);
                }
                out.push_str(w.text);
                if w.selected {
                    out.push_str(&self.options.stop_sel);
                }
            }
        }
        out
    }
}

pub fn headline(
    ctx: &FuncCtx,
    config: &ConfigDef,
    text: &str,
    query: &TsQuery,
    options: &Options,
) -> TsResult<String> {
    let operands = query.operands();
    let mut words = document(ctx, config, &operands, text)?;
    if words.is_empty() {
        return Ok(String::new());
    }
    let empty = Node::Val(Operand { word: String::new(), weight: 0, prefix: false });
    let root = query.root.as_ref().unwrap_or(&empty);
    let terms = if query.root.is_some() && !options.highlight_all {
        locations(root, &Span { words: &words, operands: &operands })?.unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut h = Headline { words: &mut words, operands: &operands, root, options };
    if options.highlight_all {
        let last = h.words.len() - 1;
        h.mark(0, last);
    } else if options.max_fragments == 0 {
        if terms.is_empty() {
            let end = h.leading();
            h.mark(0, end);
        } else {
            h.select_one(&terms);
        }
    } else if terms.is_empty() {
        let end = h.leading();
        h.mark(0, end);
    } else {
        h.select_fragments(&terms);
    }
    Ok(h.render())
}
