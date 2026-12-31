use super::regex_parser::Parser;
use super::regex_vm::expand_backrefs;
use super::{
    AssertKind, CharSet, Flavor, Node, PResult, RegexFlags, E_BADOPT, E_BADPAT, E_BADRPT, E_PAREN,
    E_TOOBIG,
};
use crate::text::locale::Ctype;
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------
// Program (compiled form)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) enum Single {
    Char(char),
    Any,
    Set(Arc<CharSet>),
}

#[derive(Debug, Clone)]
pub(super) enum Inst {
    One(Single),
    /// Repetition of a single-character matcher; `max == u32::MAX` means unbounded.
    Rep { one: Single, min: u32, max: u32, greedy: bool },
    /// Try the first target, on failure the second.
    Split(usize, usize),
    Jmp(usize),
    Save(usize),
    Assert(AssertKind),
    Backref(usize),
    /// Look-around: body follows at pc+1 and ends with `LookEnd`; continue at `end`.
    Look { ahead: bool, neg: bool, minw: usize, maxw: usize, end: usize },
    LookEnd,
    Mark(usize),
    EmptyCheck { slot: usize, exit: usize },
    Match,
    /// A part that runs up to `end` (with its `LookEnd`), matched to the longest or shortest end.
    Span { longest: bool, end: usize },
}

/// The match-length preference of a RE as PostgreSQL derives it (`Some(true)` is longest): that of
/// its first part that has one, except that branches joined by `|` always prefer the longest.
fn preference(n: &Node) -> Option<bool> {
    match n {
        Node::Alt(_) | Node::Longest(_) => Some(true),
        Node::Shortest(_) => Some(false),
        Node::Cat(v) => v.iter().find_map(preference),
        Node::Group(x, _) => preference(x),
        Node::Repeat(x, min, max, greedy) => {
            if *max == Some(*min) {
                preference(x)
            } else {
                Some(*greedy)
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(super) struct Program {
    pub(super) ctype: Ctype,
    pub(super) insts: Vec<Inst>,
    pub(super) nslots: usize,
    pub(super) ngroups: usize,
    pub(super) icase: bool,
    pub(super) nlstop: bool,
    pub(super) nlanch: bool,
    pub(super) longest: bool,
    pub(super) first_char: Option<char>,
    pub(super) anchored: bool,
    /// The search-pass program for a pattern with back references (`None` otherwise).
    pub(super) approx: Option<Box<Program>>,
}

const MAX_INSTS: usize = 400_000;
/// About the arcs that fit in PG's `REG_MAX_COMPILE_SPACE`, 500000 states with four arcs each.
const MAX_ARCS: usize = 2_440_000;

/// PG's NFA loses its empty arcs (`fixempties`): then each character has an arc to each character that can follow
/// it, which grows with the square of the pattern where much of it may be empty. Count them up to the limit. A class
/// counts as one arc and a counted repetition as one state, so this never counts more than PG does.
fn check_arcs(insts: &[Inst]) -> PResult<()> {
    let mut seen = vec![usize::MAX; insts.len()];
    let (mut arcs, mut steps) = (0usize, 0usize);
    let mut todo = Vec::new();
    for (from, inst) in insts.iter().enumerate() {
        match inst {
            Inst::One(_) => todo.push(from + 1),
            Inst::Rep { max, .. } => {
                todo.push(from + 1);
                if *max > 1 {
                    todo.push(from);
                }
            }
            _ => continue,
        }
        while let Some(pc) = todo.pop() {
            let Some(mark) = seen.get_mut(pc) else { continue };
            if std::mem::replace(mark, from) == from {
                continue;
            }
            steps += 1;
            match &insts[pc] {
                Inst::One(_) => arcs += 1,
                Inst::Rep { min, .. } => {
                    arcs += 1;
                    if *min == 0 {
                        todo.push(pc + 1);
                    }
                }
                Inst::Split(a, b) => todo.extend([*a, *b]),
                Inst::Jmp(to) => todo.push(*to),
                Inst::Look { end, .. } => todo.push(*end),
                Inst::EmptyCheck { exit, .. } => todo.extend([pc + 1, *exit]),
                Inst::Match | Inst::LookEnd => {}
                _ => todo.push(pc + 1),
            }
            // Empty steps are bounded too: each is work of the same kind.
            if arcs > MAX_ARCS || steps > 4 * MAX_ARCS {
                return Err(E_TOOBIG);
            }
        }
    }
    Ok(())
}
pub(super) const INF: usize = usize::MAX;

fn width(n: &Node) -> (usize, usize) {
    match n {
        Node::Empty | Node::Assert(_) | Node::Look { .. } => (0, 0),
        Node::Char(_) | Node::Any | Node::Set(_) => (1, 1),
        Node::Cat(v) => v.iter().fold((0usize, 0usize), |(a, b), x| {
            let (c, d) = width(x);
            (a.saturating_add(c), if b == INF || d == INF { INF } else { b.saturating_add(d) })
        }),
        Node::Alt(v) => {
            let mut lo = INF;
            let mut hi = 0usize;
            for x in v {
                let (c, d) = width(x);
                lo = lo.min(c);
                hi = hi.max(d);
            }
            (if lo == INF { 0 } else { lo }, hi)
        }
        Node::Group(x, _) | Node::Shortest(x) | Node::Longest(x) => width(x),
        Node::Repeat(x, m, mx, _) => {
            let (c, d) = width(x);
            let lo = c.saturating_mul(*m as usize);
            let hi = match mx {
                None => {
                    if d == 0 {
                        0
                    } else {
                        INF
                    }
                }
                Some(k) => {
                    if d == INF {
                        INF
                    } else {
                        d.saturating_mul(*k as usize)
                    }
                }
            };
            (lo, hi)
        }
        Node::Backref(_) => (0, INF),
    }
}

fn has_choice(n: &Node) -> bool {
    match n {
        Node::Alt(_) => true,
        Node::Repeat(x, m, mx, _) => *mx != Some(*m) || has_choice(x),
        Node::Cat(v) => v.iter().any(has_choice),
        Node::Group(x, _) | Node::Shortest(x) | Node::Longest(x) => has_choice(x),
        _ => false,
    }
}

fn first_info(n: &Node) -> (Option<char>, bool) {
    match n {
        Node::Char(c) => (Some(*c), false),
        Node::Assert(AssertKind::Bol) => (None, true),
        Node::Cat(v) => v.first().map(first_info).unwrap_or((None, false)),
        Node::Group(x, _) | Node::Shortest(x) | Node::Longest(x) => first_info(x),
        Node::Repeat(x, m, _, _) if *m >= 1 => first_info(x),
        _ => (None, false),
    }
}

/// The number of places where matching `n` has a choice (variable quantifiers and alternations),
/// and whether any of those quantifiers has a greediness other than `greedy`.
fn choices(n: &Node, greedy: bool) -> (usize, bool) {
    let sum = |v: &[Node]| {
        v.iter().map(|x| choices(x, greedy)).fold((0, false), |a, b| (a.0 + b.0, a.1 || b.1))
    };
    match n {
        Node::Cat(v) => sum(v),
        Node::Alt(v) => {
            let (c, d) = sum(v);
            (c + 1, d)
        }
        Node::Group(x, _) => choices(x, greedy),
        // A nested `{m,m}` states its own preference.
        Node::Shortest(x) => (choices(x, greedy).0, greedy),
        Node::Longest(x) => (choices(x, greedy).0, !greedy),
        Node::Repeat(x, min, max, g) => {
            let (c, d) = choices(x, greedy);
            if *max == Some(*min) {
                (c * (*min).min(2) as usize, d)
            } else {
                (c + 1, d || *g != greedy)
            }
        }
        _ => (0, false),
    }
}

fn as_single(n: &Node) -> Option<Single> {
    match n {
        Node::Char(c) => Some(Single::Char(*c)),
        Node::Any => Some(Single::Any),
        Node::Set(s) => Some(Single::Set(s.clone())),
        _ => None,
    }
}

struct Emitter {
    insts: Vec<Inst>,
    ngroups: usize,
    nregs: usize,
}

impl Emitter {
    /// Emit `x` so that it prefers the longest (or shortest) match as a whole. Its own quantifiers
    /// and captures keep their preferences: when overriding them would not come to the same thing,
    /// the matcher first fixes where `x` ends and then matches `x` up to there.
    fn emit_preferring(&mut self, x: &Node, longest: bool) -> PResult<()> {
        let (choices, disagrees) = choices(x, longest);
        if !disagrees || choices < 2 {
            return self.emit(x, Some(longest));
        }
        let idx = self.insts.len();
        self.insts.push(Inst::Span { longest, end: 0 });
        self.emit(x, None)?;
        self.insts.push(Inst::LookEnd);
        let end = self.insts.len();
        self.insts[idx] = Inst::Span { longest, end };
        Ok(())
    }

    fn emit(&mut self, n: &Node, force: Option<bool>) -> PResult<()> {
        if self.insts.len() > MAX_INSTS {
            return Err(E_TOOBIG);
        }
        match n {
            Node::Empty => {}
            Node::Char(_) | Node::Any | Node::Set(_) => {
                if let Some(s) = as_single(n) {
                    self.insts.push(Inst::One(s));
                }
            }
            Node::Cat(v) => {
                for x in v {
                    self.emit(x, force)?;
                }
            }
            Node::Alt(v) => {
                let mut jumps: Vec<usize> = Vec::new();
                for (i, b) in v.iter().enumerate() {
                    if i + 1 < v.len() {
                        let split = self.insts.len();
                        self.insts.push(Inst::Split(split + 1, 0));
                        self.emit(b, force)?;
                        jumps.push(self.insts.len());
                        self.insts.push(Inst::Jmp(0));
                        let next = self.insts.len();
                        self.insts[split] = Inst::Split(split + 1, next);
                    } else {
                        self.emit(b, force)?;
                    }
                }
                let end = self.insts.len();
                for j in jumps {
                    self.insts[j] = Inst::Jmp(end);
                }
            }
            Node::Group(x, k) => {
                self.insts.push(Inst::Save(2 * k));
                self.emit(x, force)?;
                self.insts.push(Inst::Save(2 * k + 1));
            }
            Node::Shortest(x) => self.emit_preferring(x, false)?,
            Node::Longest(x) => self.emit_preferring(x, true)?,
            Node::Assert(k) => self.insts.push(Inst::Assert(*k)),
            Node::Backref(k) => self.insts.push(Inst::Backref(*k)),
            Node::Look { ahead, neg, node } => {
                let (minw, maxw) = width(node);
                let idx = self.insts.len();
                self.insts.push(Inst::Look { ahead: *ahead, neg: *neg, minw, maxw, end: 0 });
                self.emit(node, force)?;
                self.insts.push(Inst::LookEnd);
                let end = self.insts.len();
                self.insts[idx] = Inst::Look { ahead: *ahead, neg: *neg, minw, maxw, end };
            }
            Node::Repeat(x, min, max, greedy) => {
                let greedy = force.unwrap_or(*greedy);
                if let Some(one) = as_single(x) {
                    let mx = max.unwrap_or(u32::MAX);
                    self.insts.push(Inst::Rep { one, min: *min, max: mx, greedy });
                    return Ok(());
                }
                if *max == Some(0) {
                    return Ok(());
                }
                for _ in 0..*min {
                    self.emit(x, force)?;
                }
                match max {
                    None => {
                        let slot = 2 * (self.ngroups + 1) + self.nregs;
                        self.nregs += 1;
                        let l = self.insts.len();
                        self.insts.push(Inst::Split(0, 0));
                        self.insts.push(Inst::Mark(slot));
                        self.emit(x, force)?;
                        let ec = self.insts.len();
                        self.insts.push(Inst::EmptyCheck { slot, exit: 0 });
                        self.insts.push(Inst::Jmp(l));
                        let exit = self.insts.len();
                        self.insts[l] = if greedy { Inst::Split(l + 1, exit) } else { Inst::Split(exit, l + 1) };
                        self.insts[ec] = Inst::EmptyCheck { slot, exit };
                    }
                    Some(mx) => {
                        let extra = mx.saturating_sub(*min);
                        let mut splits: Vec<usize> = Vec::new();
                        for _ in 0..extra {
                            let sp = self.insts.len();
                            self.insts.push(Inst::Split(0, 0));
                            self.emit(x, force)?;
                            splits.push(sp);
                        }
                        let end = self.insts.len();
                        for sp in splits {
                            self.insts[sp] = if greedy { Inst::Split(sp + 1, end) } else { Inst::Split(end, sp + 1) };
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn build(pattern: &str, flags: RegexFlags) -> PResult<Program> {
    let mut flavor = if flags.basic && flags.literal {
        Flavor::Ere
    } else if flags.basic {
        Flavor::Bre
    } else if flags.literal {
        Flavor::Quote
    } else {
        Flavor::Are
    };
    let mut expanded = flags.expanded;
    let mut icase = flags.case_insensitive;
    let mut nlstop = flags.newline_sensitive || flags.partial_newline;
    let mut nlanch = flags.newline_sensitive || flags.inverse_partial_newline;
    let c: Vec<char> = pattern.chars().collect();
    let mut i = 0usize;
    if flavor != Flavor::Quote {
        if c.len() >= 4 && c[0] == '*' && c[1] == '*' && c[2] == '*' {
            match c[3] {
                '?' => return Err(E_BADPAT),
                '=' => {
                    flavor = Flavor::Quote;
                    expanded = false;
                    nlstop = false;
                    nlanch = false;
                    i = 4;
                }
                ':' => {
                    flavor = Flavor::Are;
                    i = 4;
                }
                _ => return Err(E_BADRPT),
            }
        }
        if flavor == Flavor::Are && c.len() >= i + 3 && c[i] == '(' && c[i + 1] == '?' && c[i + 2].is_ascii_alphabetic() {
            i += 2;
            while i < c.len() && c[i].is_ascii_alphabetic() {
                match c[i] {
                    'b' => flavor = Flavor::Bre,
                    'c' => icase = false,
                    'e' => flavor = Flavor::Ere,
                    'i' => icase = true,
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
                    't' => expanded = false,
                    'w' => {
                        nlstop = false;
                        nlanch = true;
                    }
                    'x' => expanded = true,
                    _ => return Err(E_BADOPT),
                }
                i += 1;
            }
            if i >= c.len() || c[i] != ')' {
                return Err(E_BADOPT);
            }
            i += 1;
            if flavor == Flavor::Quote {
                expanded = false;
                nlstop = false;
                nlanch = false;
            }
        }
    }
    let mut p = Parser { c, i, flavor, expanded, nopen: 0, defined: vec![true], depth: 0, byte_order: flags.byte_order };
    let node = p.parse_alt(false, false)?;
    if !p.eof() {
        // Only reachable through an unmatched close in BRE/ARE contexts already reported above.
        return Err(E_PAREN);
    }
    let ngroups = p.nopen;
    let mut em = Emitter { insts: Vec::new(), ngroups, nregs: 0 };
    em.emit(&node, None)?;
    em.insts.push(Inst::Match);
    check_arcs(&em.insts)?;
    let (fc, anch) = first_info(&node);
    let first_char = if icase { None } else { fc };
    let anchored = anch && !nlanch;
    let longest = preference(&node) != Some(false) && has_choice(&node);
    let approx = if em.insts.iter().any(|i| matches!(i, Inst::Backref(_))) {
        let mut groups = Vec::new();
        let search = expand_backrefs(&node, &mut groups)?;
        let mut sem = Emitter { insts: Vec::new(), ngroups, nregs: 0 };
        sem.emit(&search, None)?;
        sem.insts.push(Inst::Match);
        Some(Box::new(Program {
            insts: sem.insts,
            nslots: 2 * (ngroups + 1) + sem.nregs,
            ngroups,
            ctype: flags.ctype,
            icase,
            nlstop,
            nlanch,
            longest: false,
            first_char: None,
            anchored: false,
            approx: None,
        }))
    } else {
        None
    };
    Ok(Program {
        insts: em.insts,
        nslots: 2 * (ngroups + 1) + em.nregs,
        ngroups,
        ctype: flags.ctype,
        icase,
        nlstop,
        nlanch,
        longest,
        first_char,
        anchored,
        approx,
    })
}
