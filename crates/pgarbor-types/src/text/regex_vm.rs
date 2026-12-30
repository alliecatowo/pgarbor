use super::regex_compile::{Inst, Program, Single, INF};
use super::{class_has, exec_error, AssertKind, Class, Node, PResult, E_TOOBIG};
use pgarbor_common::Result;

// ---------------------------------------------------------------------------------------------
// Matcher
// ---------------------------------------------------------------------------------------------

pub(super) const UNSET: usize = usize::MAX;
pub(super) const STEP_LIMIT: u64 = 50_000_000;
const STACK_LIMIT: usize = 4_000_000;

enum Bt {
    Branch(usize, usize),
    Restore(usize, usize),
    RepG { pc: usize, lo: usize, hi: usize },
    RepL { pc: usize, pos: usize, count: u32 },
    /// Try the next end of the `Span` at `pc`, which starts at `from`.
    Span { pc: usize, from: usize, to: usize },
}

pub(super) struct Vm<'a> {
    pub(super) p: &'a Program,
    pub(super) s: &'a [char],
    pub(super) slots: Vec<usize>,
    pub(super) steps: u64,
    pub(super) best: Option<(usize, Vec<usize>)>,
    pub(super) longest: bool,
    /// When set, only a match that ends here counts.
    pub(super) target: Option<usize>,
}

impl<'a> Vm<'a> {
    fn single(&self, one: &Single, c: char) -> bool {
        match one {
            Single::Char(x) => *x == c || (self.p.icase && self.p.ctype.lower_char(*x) == self.p.ctype.lower_char(c)),
            Single::Any => !(self.p.nlstop && c == '\n'),
            Single::Set(set) => set.matches(c, self.p.ctype, self.p.icase, self.p.nlstop),
        }
    }

    fn check_assert(&self, k: AssertKind, pos: usize) -> bool {
        let s = self.s;
        let n = s.len();
        let is_word = |c| class_has(Class::Word, c, self.p.ctype);
        let before = pos > 0 && is_word(s[pos - 1]);
        let after = pos < n && is_word(s[pos]);
        match k {
            AssertKind::Bol => pos == 0 || (self.p.nlanch && s[pos - 1] == '\n'),
            AssertKind::Eol => pos == n || (self.p.nlanch && s[pos] == '\n'),
            AssertKind::StartStr => pos == 0,
            AssertKind::EndStr => pos == n,
            AssertKind::WordStart => !before && after,
            AssertKind::WordEnd => before && !after,
            AssertKind::WordBoundary => before != after,
            AssertKind::NotWordBoundary => before == after,
        }
    }

    /// Run from `pc0` at `pos0`. `sub` is `None` for the top-level program and `Some(must_end)` for
    /// a look-around body.
    pub(super) fn run(&mut self, pc0: usize, pos0: usize, sub: Option<Option<usize>>) -> PResult<bool> {
        if pgarbor_common::stack::check().is_err() { return Err(E_TOOBIG); }
        let prog: &'a Program = self.p;
        let s: &'a [char] = self.s;
        let n = s.len();
        let mut stack: Vec<Bt> = Vec::new();
        let mut pc = pc0;
        let mut pos = pos0;
        'outer: loop {
            self.steps += 1;
            if self.steps > STEP_LIMIT || stack.len() > STACK_LIMIT {
                return Err(E_TOOBIG);
            }
            let mut ok = true;
            match &prog.insts[pc] {
                Inst::One(one) => {
                    if pos < n && self.single(one, s[pos]) {
                        pos += 1;
                        pc += 1;
                    } else {
                        ok = false;
                    }
                }
                Inst::Rep { one, min, max, greedy } => {
                    let mn = *min as usize;
                    if *greedy {
                        let maxc = if *max == u32::MAX { usize::MAX } else { *max as usize };
                        let mut c = 0usize;
                        while c < maxc && pos + c < n && self.single(one, s[pos + c]) {
                            c += 1;
                        }
                        self.steps += c as u64;
                        if c < mn {
                            ok = false;
                        } else {
                            if c > mn {
                                stack.push(Bt::RepG { pc: pc + 1, lo: pos + mn, hi: pos + c - 1 });
                            }
                            pos += c;
                            pc += 1;
                        }
                    } else {
                        let mut good = pos + mn <= n;
                        if good {
                            for k in 0..mn {
                                if !self.single(one, s[pos + k]) {
                                    good = false;
                                    break;
                                }
                            }
                        }
                        if !good {
                            ok = false;
                        } else {
                            pos += mn;
                            if *max == u32::MAX || *min < *max {
                                stack.push(Bt::RepL { pc, pos, count: *min });
                            }
                            pc += 1;
                        }
                    }
                }
                Inst::Split(a, b) => {
                    stack.push(Bt::Branch(*b, pos));
                    pc = *a;
                }
                Inst::Jmp(t) => pc = *t,
                Inst::Save(k) => {
                    stack.push(Bt::Restore(*k, self.slots[*k]));
                    self.slots[*k] = pos;
                    pc += 1;
                }
                Inst::Mark(k) => {
                    stack.push(Bt::Restore(*k, self.slots[*k]));
                    self.slots[*k] = pos;
                    pc += 1;
                }
                Inst::EmptyCheck { slot, exit } => {
                    if self.slots[*slot] == pos {
                        pc = *exit;
                    } else {
                        pc += 1;
                    }
                }
                Inst::Assert(k) => {
                    if self.check_assert(*k, pos) {
                        pc += 1;
                    } else {
                        ok = false;
                    }
                }
                Inst::Backref(k) => {
                    let a = self.slots[2 * k];
                    let b = self.slots[2 * k + 1];
                    if a == UNSET || b == UNSET || b < a {
                        ok = false;
                    } else {
                        let len = b - a;
                        let mut good = pos + len <= n;
                        if good {
                            for t in 0..len {
                                let x = s[a + t];
                                let y = s[pos + t];
                                if x != y && !(prog.icase && prog.ctype.lower_char(x) == prog.ctype.lower_char(y)) {
                                    good = false;
                                    break;
                                }
                            }
                        }
                        if good {
                            pos += len;
                            pc += 1;
                        } else {
                            ok = false;
                        }
                    }
                }
                Inst::Look { ahead, neg, minw, maxw, end } => {
                    let found = if *ahead {
                        self.run(pc + 1, pos, Some(None))?
                    } else {
                        let mut f = false;
                        if pos >= *minw {
                            let lo = if *maxw == INF { 0 } else { pos.saturating_sub(*maxw) };
                            let mut st = pos - *minw;
                            loop {
                                if self.run(pc + 1, st, Some(Some(pos)))? {
                                    f = true;
                                    break;
                                }
                                if st <= lo {
                                    break;
                                }
                                st -= 1;
                            }
                        }
                        f
                    };
                    if found != *neg {
                        pc = *end;
                    } else {
                        ok = false;
                    }
                }
                Inst::Span { longest, .. } => {
                    stack.push(Bt::Span { pc, from: pos, to: if *longest { n } else { pos } });
                    ok = false;
                }
                Inst::LookEnd => match sub {
                    Some(me) => {
                        if me.is_none_or(|m| m == pos) {
                            return Ok(true);
                        }
                        ok = false;
                    }
                    None => ok = false,
                },
                Inst::Match => {
                    if self.target.is_some_and(|t| t != pos) {
                        ok = false;
                    } else if self.longest {
                        let better = match &self.best {
                            None => true,
                            Some((e, _)) => pos > *e,
                        };
                        if better {
                            self.best = Some((pos, self.slots.clone()));
                        }
                        if pos == n {
                            return Ok(true);
                        }
                        ok = false;
                    } else {
                        self.best = Some((pos, self.slots.clone()));
                        return Ok(true);
                    }
                }
            }
            if ok {
                continue;
            }
            // Backtrack.
            loop {
                match stack.pop() {
                    None => return Ok(sub.is_none() && self.best.is_some()),
                    Some(Bt::Span { pc: p, from, to }) => {
                        let Inst::Span { longest, end } = prog.insts[p] else { continue };
                        if longest && to > from {
                            stack.push(Bt::Span { pc: p, from, to: to - 1 });
                        } else if !longest && to < n {
                            stack.push(Bt::Span { pc: p, from, to: to + 1 });
                        }
                        self.steps += 1;
                        if self.steps > STEP_LIMIT {
                            return Err(E_TOOBIG);
                        }
                        let before = self.slots.clone();
                        if self.run(p + 1, from, Some(Some(to)))? {
                            // Backtracking past here must undo the captures the body set.
                            for (k, old) in before.into_iter().enumerate() {
                                if self.slots[k] != old {
                                    stack.push(Bt::Restore(k, old));
                                }
                            }
                            pc = end;
                            pos = to;
                            continue 'outer;
                        }
                    }
                    Some(Bt::Branch(p, q)) => {
                        pc = p;
                        pos = q;
                        continue 'outer;
                    }
                    Some(Bt::Restore(k, old)) => {
                        self.slots[k] = old;
                    }
                    Some(Bt::RepG { pc: p, lo, hi }) => {
                        if hi > lo {
                            stack.push(Bt::RepG { pc: p, lo, hi: hi - 1 });
                        }
                        pc = p;
                        pos = hi;
                        continue 'outer;
                    }
                    Some(Bt::RepL { pc: p, pos: q, count }) => {
                        if let Inst::Rep { one, max, .. } = &prog.insts[p]
                            && (*max == u32::MAX || count < *max) && q < n && self.single(one, s[q]) {
                                stack.push(Bt::RepL { pc: p, pos: q + 1, count: count + 1 });
                                pc = p + 1;
                                pos = q + 1;
                                continue 'outer;
                            }
                    }
                }
            }
        }
    }
}

/// PostgreSQL's search-pass copy of a back reference: `dupnfa` copies the referenced group, and
/// `removeconstraints` drops every constraint in the copy (anchors and lookarounds alike).
fn search_copy_of(g: &Node) -> Node {
    match g {
        Node::Assert(_) | Node::Look { .. } => Node::Empty,
        Node::Group(b, k) => Node::Group(Box::new(search_copy_of(b)), *k),
        Node::Cat(v) => Node::Cat(v.iter().map(search_copy_of).collect()),
        Node::Alt(v) => Node::Alt(v.iter().map(search_copy_of).collect()),
        Node::Repeat(x, min, max, greedy) => Node::Repeat(Box::new(search_copy_of(x)), *min, *max, *greedy),
        Node::Shortest(x) => Node::Shortest(Box::new(search_copy_of(x))),
        Node::Longest(x) => Node::Longest(Box::new(search_copy_of(x))),
        other => other.clone(),
    }
}

/// `n` with each back reference replaced by the search copy of its group, the way PostgreSQL's
/// `makesearch` builds the search NFA. `groups[k]` holds group k as already expanded.
pub(super) fn expand_backrefs(n: &Node, groups: &mut Vec<Option<Node>>) -> PResult<Node> {
    Ok(match n {
        // A group the parser dropped (`(x){0}`) is no group to copy: a back reference to it never
        // matches in the real search, so the approximation may read it as empty.
        Node::Backref(k) => match groups.get(*k).and_then(|g| g.as_ref()) {
            Some(g) => search_copy_of(g),
            None => Node::Empty,
        },
        Node::Group(b, k) => {
            let e = expand_backrefs(b, groups)?;
            if groups.len() <= *k {
                groups.resize(*k + 1, None);
            }
            groups[*k] = Some(e.clone());
            Node::Group(Box::new(e), *k)
        }
        Node::Cat(v) => Node::Cat(v.iter().map(|x| expand_backrefs(x, groups)).collect::<PResult<_>>()?),
        Node::Alt(v) => Node::Alt(v.iter().map(|x| expand_backrefs(x, groups)).collect::<PResult<_>>()?),
        Node::Repeat(x, min, max, greedy) => Node::Repeat(Box::new(expand_backrefs(x, groups)?), *min, *max, *greedy),
        Node::Shortest(x) => Node::Shortest(Box::new(expand_backrefs(x, groups)?)),
        Node::Longest(x) => Node::Longest(Box::new(expand_backrefs(x, groups)?)),
        Node::Look { ahead, neg, node } => {
            Node::Look { ahead: *ahead, neg: *neg, node: Box::new(expand_backrefs(node, groups)?) }
        }
        other => other.clone(),
    })
}

/// Whether `prog` matches exactly `s[from..end]` when back references read as any text.
fn approx_matches(prog: &Program, s: &[char], from: usize, end: usize) -> Result<bool> {
    let mut vm = Vm {
        p: prog,
        s,
        slots: vec![UNSET; prog.nslots],
        steps: 0,
        best: None,
        longest: false,
        target: Some(end),
    };
    vm.run(0, from, None).map_err(exec_error)
}

/// PostgreSQL's search loop (`cfindloop`) tries a start at the end of the subject only when the
/// earliest match of its search pass (back references read as any text) ends there, reached by
/// stepping past each earlier match end. A real match at the end is otherwise not reported.
fn end_start_reached(approx: &Program, s: &[char], from: usize) -> Result<bool> {
    let n = s.len();
    let mut cur = from;
    loop {
        let mut close = None;
        'search: for e in cur..=n {
            for b in cur..=e {
                if approx_matches(approx, s, b, e)? {
                    close = Some(e);
                    break 'search;
                }
            }
        }
        let Some(close) = close else { return Ok(false) };
        if close == n {
            return Ok(true);
        }
        cur = close + 1;
        if cur >= n {
            return Ok(false);
        }
    }
}

/// Search `s` for `prog` starting at char index `from`. Returns capture slots (char indices).
pub(super) fn exec_slots(prog: &Program, s: &[char], from: usize, first_only: bool) -> Result<Option<Vec<usize>>> {
    let n = s.len();
    if from > n {
        return Ok(None);
    }
    let mut vm = Vm {
        p: prog,
        s,
        slots: vec![UNSET; prog.nslots],
        steps: 0,
        best: None,
        longest: prog.longest && !first_only,
        target: None,
    };
    let mut st = from;
    while st <= n {
        if let Some(fc) = prog.first_char {
            while st < n && s[st] != fc {
                st += 1;
            }
            if st >= n {
                break;
            }
        }
        if prog.anchored && st != 0 {
            break;
        }
        for x in vm.slots.iter_mut() {
            *x = UNSET;
        }
        vm.best = None;
        let hit = vm.run(0, st, None).map_err(exec_error)?;
        if hit && st == n
            && let Some(approx) = prog.approx.as_deref()
                && !end_start_reached(approx, s, from)? {
                    break;
                }
        if hit
            && let Some((end, mut slots)) = vm.best.take() {
                slots[0] = st;
                slots[1] = end;
                return Ok(Some(slots));
            }
        st += 1;
    }
    Ok(None)
}
