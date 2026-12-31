//! `ts_headline`: the excerpt of a document that shows the query matches.
use crate::tslex::parser as p;
use super::config::ConfigDef;
use super::matching::{evaluate, phrase, Matches, Tri};
use super::query::{Node, Operand, TsQuery};
use super::TsResult;
use crate::context::FuncCtx;
use std::rc::Rc;

#[path = "headline_doc.rs"]
mod headline_doc;
use headline_doc::{document, Span, Word};
pub use headline_doc::Options;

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
