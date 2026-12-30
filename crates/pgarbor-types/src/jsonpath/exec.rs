//! Path evaluation (PG `jsonpath_exec.c`).

#[path = "exec_methods.rs"]
mod methods;

use super::datetime::{Dt, Zone};
use crate::text::locale::Ctype;
use super::{Arith, Cmp, JsonPath, Node};
use crate::json::Jsonb;
use crate::numeric::{arith, io as nio, Numeric};
use crate::text::regex;
use pgarbor_common::{PgError, Result, SqlState};
use std::borrow::Cow;
use std::cmp::Ordering;

/// One item of an SQL/JSON sequence.
#[derive(Clone, Debug, PartialEq)]
pub enum Item<'a> {
    Json(Cow<'a, Jsonb>),
    Datetime(Dt),
}

fn arithmetic_step<'a>(op: Arith, left: &[Item<'a>], right: &[Item<'a>]) -> Exec<Item<'a>> {
    let sym = match op {
        Arith::Add => "+",
        Arith::Sub => "-",
        Arith::Mul => "*",
        Arith::Div => "/",
        Arith::Mod => "%",
    };
    let single = |v: &[Item<'a>], side: &str| -> Exec<Numeric> {
        match v {
            [one] => one.number().cloned(),
            _ => None,
        }
        .ok_or_else(|| soft(b"22038", format!("{side} operand of jsonpath operator {sym} is not a single numeric value")))
    };
    let x = single(left, "left")?;
    let y = single(right, "right")?;
    let r = match op {
        Arith::Add => arith::add(&x, &y),
        Arith::Sub => arith::sub(&x, &y),
        Arith::Mul => arith::mul(&x, &y),
        Arith::Div => arith::div(&x, &y),
        Arith::Mod => arith::modulo(&x, &y),
    }
    .map_err(Fail::Soft)?;
    Ok(Item::owned(Jsonb::Number(r)))
}

impl<'a> Item<'a> {
    pub fn owned(j: Jsonb) -> Item<'a> {
        Item::Json(Cow::Owned(j))
    }

    /// The item as a jsonb value (datetimes become ISO strings).
    pub fn to_jsonb(&self) -> Result<Jsonb> {
        Ok(match self {
            Item::Json(j) => j.as_ref().clone(),
            Item::Datetime(d) => Jsonb::String(d.format()?),
        })
    }

    fn json(&self) -> Option<&Jsonb> {
        match self {
            Item::Json(j) => Some(j),
            Item::Datetime(_) => None,
        }
    }

    fn array(&self) -> Option<&[Jsonb]> {
        match self.json() {
            Some(Jsonb::Array(a)) => Some(a),
            _ => None,
        }
    }

    fn number(&self) -> Option<&Numeric> {
        match self.json() {
            Some(Jsonb::Number(n)) => Some(n),
            _ => None,
        }
    }

    fn string(&self) -> Option<&str> {
        match self.json() {
            Some(Jsonb::String(s)) => Some(s),
            _ => None,
        }
    }

    /// The elements of an array item, keeping borrows where possible.
    fn elements(&self) -> Vec<Item<'a>> {
        match self {
            Item::Json(Cow::Borrowed(Jsonb::Array(a))) => a.iter().map(|v| Item::Json(Cow::Borrowed(v))).collect(),
            Item::Json(Cow::Owned(Jsonb::Array(a))) => a.iter().map(|v| Item::owned(v.clone())).collect(),
            _ => Vec::new(),
        }
    }

    /// The values of an array or object item.
    fn children(&self) -> Vec<Item<'a>> {
        match self {
            Item::Json(Cow::Borrowed(Jsonb::Object(o))) => o.iter().map(|(_, v)| Item::Json(Cow::Borrowed(v))).collect(),
            Item::Json(Cow::Owned(Jsonb::Object(o))) => o.iter().map(|(_, v)| Item::owned(v.clone())).collect(),
            _ => self.elements(),
        }
    }

    fn member(&self, encoding: i32, key: &str) -> Option<Item<'a>> {
        match self {
            Item::Json(Cow::Borrowed(j)) => j.get_key_in(encoding, key).map(|v| Item::Json(Cow::Borrowed(v))),
            Item::Json(Cow::Owned(j)) => j.get_key_in(encoding, key).map(|v| Item::owned(v.clone())),
            Item::Datetime(_) => None,
        }
    }
}

/// Values of `$name` variables.
#[derive(Default)]
pub struct Vars<'a> {
    pub named: Vec<(String, Item<'a>)>,
}

impl<'a> Vars<'a> {
    /// The `vars` argument of the `jsonb_path_*` functions.
    pub fn from_object(vars: &'a Jsonb) -> Result<Vars<'a>> {
        let Jsonb::Object(pairs) = vars else {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "\"vars\" argument is not an object")
                .with_detail("Jsonpath parameters should be encoded as key-value pairs of \"vars\" object."));
        };
        Ok(Vars { named: pairs.iter().map(|(k, v)| (k.clone(), Item::Json(Cow::Borrowed(v)))).collect() })
    }
}

/// An evaluation error. `Soft` errors are what `silent` and filters suppress.
enum Fail {
    Soft(PgError),
    Hard(PgError),
    /// An existence check has its first item: nothing more needs evaluating.
    Stop,
}

impl From<PgError> for Fail {
    fn from(e: PgError) -> Fail {
        Fail::Hard(e)
    }
}

type Exec<T> = std::result::Result<T, Fail>;

fn soft(code: &[u8; 5], msg: impl Into<String>) -> Fail {
    Fail::Soft(PgError::new(SqlState(*code), msg))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tri {
    True,
    False,
    Unknown,
}

pub fn compile_regex(pattern: &str, flags: &str, ctype: Ctype) -> Result<regex::Regex> {
    let has = |c| flags.contains(c);
    let mut options = String::new();
    if has('i') {
        options.push('i');
    }
    if has('q') {
        options.push('q');
    } else {
        // `.` matches newline only with `s`; `^`/`$` match at line breaks only with `m`.
        match (has('s'), has('m')) {
            (false, true) => options.push('n'),
            (false, false) => options.push('p'),
            (true, true) => options.push('w'),
            (true, false) => {}
        }
    }
    regex::compile(pattern, regex::RegexFlags { ctype, ..regex::parse_flags(&options)? })
}

struct Walker<'v, 'a> {
    strict: bool,
    root: Item<'a>,
    vars: &'v Vars<'a>,
    zone: Zone<'v>,
    /// The database encoding: object keys are searched in its order.
    encoding: i32,
    /// Inside `.**`, PG ignores structural errors even in strict mode.
    ignore_structural: bool,
    /// Size of the innermost subscripted array, for `last`.
    last: Option<usize>,
    /// Number of objects `.keyvalue()` has generated, for their ids.
    generated: i64,
    /// Only whether the path yields an item matters (lax existence checks).
    /// Nesting depth of an existence check's own path, whose items nothing collects; 0 if none.
    exists_at: u32,
    /// Soft errors are not reported: a silent call, or inside a predicate.
    quiet: bool,
    warnings: Vec<PgError>,
    first_only: bool,
    /// How many `eval` calls are active; the path's own result list is filled at depth one.
    nesting: u32,
}

const MAX_DEPTH: u32 = 512;

impl<'v, 'a> Walker<'v, 'a> {
    fn lax(&self) -> bool {
        !self.strict
    }

    /// A structural error: raised in strict mode only.
    fn structural(&self, code: &[u8; 5], msg: impl Into<String>) -> Exec<()> {
        if self.strict && !self.ignore_structural { Err(soft(code, msg)) } else { Ok(()) }
    }

    /// Stop an existence check that has just added an item to the path's own result list.
    fn halt(&self) -> Exec<()> {
        if self.first_only && self.nesting == 1 { Err(Fail::Stop) } else { Ok(()) }
    }

    fn eval(&mut self, node: &Node, cur: &Item<'a>, out: &mut Vec<Item<'a>>) -> Exec<()> {
        self.nesting += 1;
        let result = self.eval_node(node, cur, out);
        self.nesting -= 1;
        result
    }

    fn eval_node(&mut self, node: &Node, cur: &Item<'a>, out: &mut Vec<Item<'a>>) -> Exec<()> {
        match node {
            Node::Null => out.push(Item::owned(Jsonb::Null)),
            Node::Bool(b) => out.push(Item::owned(Jsonb::Bool(*b))),
            Node::Number(n) => out.push(Item::owned(Jsonb::Number(n.clone()))),
            Node::String(s) => out.push(Item::owned(Jsonb::String(s.clone()))),
            Node::Variable(name) => out.push(self.variable(name)?),
            Node::Root => out.push(self.root.clone()),
            Node::Current => out.push(cur.clone()),
            Node::Last => {
                let size = self.last.ok_or_else(|| PgError::internal("jsonpath: LAST outside a subscript"))?;
                out.push(Item::owned(Jsonb::Number(Numeric::from_i64(size as i64 - 1))));
            }
            Node::Chain(head, steps) => {
                let mut heads = Vec::new();
                let done = self.eval(head, cur, &mut heads);
                for h in heads {
                    self.walk(steps, h, cur, out, 0)?;
                }
                done?;
            }
            Node::Arith(..) => out.push(self.arithmetic(node, cur)?),
            Node::Plus(a) | Node::Minus(a) => {
                let minus = matches!(node, Node::Minus(_));
                for item in self.unwrapped(a, cur)? {
                    let Some(n) = item.number() else {
                        // PG: a lax existence check that collects no list skips non-numbers.
                        if self.nesting == self.exists_at {
                            continue;
                        }
                        let op = if minus { '-' } else { '+' };
                        return Err(soft(b"2203B", format!("operand of unary jsonpath operator {op} is not a numeric value")));
                    };
                    let v = if minus { arith::neg(n)? } else { n.clone() };
                    out.push(Item::owned(Jsonb::Number(v)));
                    self.halt()?;
                }
            }
            predicate => {
                let v = self.test(predicate, cur)?;
                out.push(Item::owned(match v {
                    Tri::True => Jsonb::Bool(true),
                    Tri::False => Jsonb::Bool(false),
                    Tri::Unknown => Jsonb::Null,
                }));
            }
        }
        Ok(())
    }

    fn variable(&self, name: &str) -> Exec<Item<'a>> {
        self.vars.named.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).ok_or_else(|| {
            Fail::Hard(PgError::new(SqlState(*b"42704"), format!("could not find jsonpath variable \"{name}\"")))
        })
    }

    /// Evaluate an operand: lax mode unwraps arrays in the result.
    fn unwrapped(&mut self, node: &Node, cur: &Item<'a>) -> Exec<Vec<Item<'a>>> {
        let mut seq = Vec::new();
        self.eval(node, cur, &mut seq)?;
        if self.strict || seq.iter().all(|i| i.array().is_none()) {
            return Ok(seq);
        }
        let mut out = Vec::new();
        for item in seq {
            if item.array().is_some() {
                out.extend(item.elements());
            } else {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// Evaluate a chain of arithmetic operators from its leftmost operand, without recursing down it.
    fn arithmetic(&mut self, top: &Node, cur: &Item<'a>) -> Exec<Item<'a>> {
        let mut spine = Vec::new();
        let mut leftmost = top;
        while let Node::Arith(op, a, b) = leftmost {
            spine.push((*op, b.as_ref()));
            leftmost = a;
        }
        let mut left = self.unwrapped(leftmost, cur)?;
        for (op, b) in spine.into_iter().rev() {
            let right = self.unwrapped(b, cur)?;
            left = vec![arithmetic_step(op, &left, &right)?];
        }
        left.pop().ok_or_else(|| PgError::internal("jsonpath: arithmetic without a result").into())
    }

    /// Run a predicate; soft errors make it unknown.
    fn test(&mut self, node: &Node, cur: &Item<'a>) -> Exec<Tri> {
        let quiet = std::mem::replace(&mut self.quiet, true);
        let result = self.test_inner(node, cur);
        self.quiet = quiet;
        match result {
            Err(Fail::Soft(_)) => Ok(Tri::Unknown),
            other => other,
        }
    }

    fn test_inner(&mut self, node: &Node, cur: &Item<'a>) -> Exec<Tri> {
        Ok(match node {
            Node::And(..) | Node::Or(..) => {
                let mut spine = Vec::new();
                let mut leftmost = node;
                while let Node::And(a, b) | Node::Or(a, b) = leftmost {
                    spine.push((matches!(leftmost, Node::And(..)), b.as_ref()));
                    leftmost = a;
                }
                let mut l = self.test(leftmost, cur)?;
                for (and, b) in spine.into_iter().rev() {
                    // False decides AND, true decides OR; the other side is then not run.
                    let decides = if and { Tri::False } else { Tri::True };
                    if l == decides {
                        continue;
                    }
                    let r = self.test(b, cur)?;
                    if r == decides || l != Tri::Unknown {
                        l = r;
                    }
                }
                l
            }
            Node::Not(a) => match self.test(a, cur)? {
                Tri::True => Tri::False,
                Tri::False => Tri::True,
                Tri::Unknown => Tri::Unknown,
            },
            Node::IsUnknown(a) => {
                if self.test(a, cur)? == Tri::Unknown { Tri::True } else { Tri::False }
            }
            Node::Exists(a) => {
                let mut seq = Vec::new();
                let outer = self.exists_at;
                self.exists_at = if self.lax() { self.nesting + 1 } else { 0 };
                let done = self.eval(a, cur, &mut seq);
                self.exists_at = outer;
                match done {
                    Ok(()) if seq.is_empty() => Tri::False,
                    Ok(()) => Tri::True,
                    Err(Fail::Soft(_)) if self.lax() && !seq.is_empty() => Tri::True,
                    Err(e) => return Err(e),
                }
            }
            Node::Compare(op, a, b) => {
                let left = self.unwrapped(a, cur)?;
                let right = self.unwrapped(b, cur)?;
                let mut pairs = Vec::new();
                'all: for l in &left {
                    for r in &right {
                        let v = self.compare(*op, l, r)?;
                        pairs.push(v);
                        if (v == Tri::True && self.lax()) || (v == Tri::Unknown && self.strict) {
                            break 'all;
                        }
                    }
                }
                self.combine(&pairs)
            }
            Node::StartsWith(a, b) => {
                let left = self.unwrapped(a, cur)?;
                let mut right = Vec::new();
                self.eval(b, cur, &mut right)?;
                let prefix = match right.as_slice() {
                    [one] => one.string().map(str::to_string),
                    _ => None,
                };
                let Some(prefix) = prefix else { return Ok(Tri::Unknown) };
                let pairs: Vec<Tri> = left
                    .iter()
                    .map(|l| match l.string() {
                        Some(s) if s.starts_with(&prefix) => Tri::True,
                        Some(_) => Tri::False,
                        None => Tri::Unknown,
                    })
                    .collect();
                self.combine(&pairs)
            }
            Node::LikeRegex { expr, pattern, flags } => {
                let left = self.unwrapped(expr, cur)?;
                let re = compile_regex(pattern, flags, self.zone.ctype)?;
                let mut pairs = Vec::with_capacity(left.len());
                for l in &left {
                    pairs.push(match l.string() {
                        Some(s) if regex::is_match(&re, s)? => Tri::True,
                        Some(_) => Tri::False,
                        None => Tri::Unknown,
                    });
                }
                self.combine(&pairs)
            }
            _ => return Err(PgError::internal("jsonpath: value used as a predicate").into()),
        })
    }

    /// Existence semantics over a sequence; strict mode lets any unknown win.
    fn combine(&self, pairs: &[Tri]) -> Tri {
        let any = |t| pairs.contains(&t);
        if self.strict && any(Tri::Unknown) {
            Tri::Unknown
        } else if any(Tri::True) {
            Tri::True
        } else if any(Tri::Unknown) {
            Tri::Unknown
        } else {
            Tri::False
        }
    }

    fn compare(&self, op: Cmp, l: &Item<'a>, r: &Item<'a>) -> Exec<Tri> {
        let truth = |b| if b { Tri::True } else { Tri::False };
        let order = match (l, r) {
            (Item::Datetime(a), Item::Datetime(b)) => a.compare(*b, &self.zone)?,
            _ => {
                let (a, b) = (l.json(), r.json());
                let null = |j: Option<&Jsonb>| matches!(j, Some(Jsonb::Null));
                if null(a) != null(b) {
                    return Ok(truth(op == Cmp::Ne));
                }
                match (a, b) {
                    (Some(Jsonb::Null), Some(Jsonb::Null)) => Some(Ordering::Equal),
                    (Some(Jsonb::Bool(a)), Some(Jsonb::Bool(b))) => Some(a.cmp(b)),
                    (Some(Jsonb::Number(a)), Some(Jsonb::Number(b))) => Some(a.pg_cmp(b)),
                    (Some(Jsonb::String(a)), Some(Jsonb::String(b))) => Some(a.as_bytes().cmp(b.as_bytes())),
                    _ => None,
                }
            }
        };
        let Some(order) = order else { return Ok(Tri::Unknown) };
        Ok(truth(match op {
            Cmp::Eq => order == Ordering::Equal,
            Cmp::Ne => order != Ordering::Equal,
            Cmp::Lt => order == Ordering::Less,
            Cmp::Le => order != Ordering::Greater,
            Cmp::Gt => order == Ordering::Greater,
            Cmp::Ge => order != Ordering::Less,
        }))
    }

}

fn recode(e: Fail, code: &[u8; 5]) -> Fail {
    match e {
        Fail::Soft(mut e) => {
            e.sqlstate = SqlState(*code);
            Fail::Soft(e)
        }
        hard => hard,
    }
}

/// Bytes `value` occupies in PG's on-disk jsonb when it starts at `at`, including alignment padding.
fn stored_size(value: &Jsonb, at: usize) -> usize {
    let pad = (4 - at % 4) % 4;
    match value {
        Jsonb::Null | Jsonb::Bool(_) => 0,
        Jsonb::String(s) => s.len(),
        Jsonb::Number(n) => pad + 4 + 2 + 2 * base10000_digits(n),
        Jsonb::Array(a) => {
            let mut end = at + pad + 4 + 4 * a.len();
            for v in a {
                end += stored_size(v, end);
            }
            end - at
        }
        Jsonb::Object(o) => {
            let mut end = at + pad + 4 + 8 * o.len() + o.iter().map(|(k, _)| k.len()).sum::<usize>();
            for (_, v) in o {
                end += stored_size(v, end);
            }
            end - at
        }
    }
}

/// Number of significant base-10000 digits, as PG stores a numeric.
fn base10000_digits(n: &Numeric) -> usize {
    let Ok(text) = nio::format_numeric(n) else { return 0 };
    let text = text.trim_start_matches('-');
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let mut digits = "0".repeat((4 - int.len() % 4) % 4);
    digits.push_str(int);
    digits.push_str(frac);
    digits.push_str(&"0".repeat((4 - frac.len() % 4) % 4));
    let groups: Vec<bool> = digits.as_bytes().chunks(4).map(|c| c.iter().any(|&d| d != b'0')).collect();
    match (groups.iter().position(|&g| g), groups.iter().rposition(|&g| g)) {
        (Some(a), Some(b)) => b - a + 1,
        _ => 0,
    }
}

/// Offset of the container `target` inside the container `value` that starts at `at`.
fn offset_of(value: &Jsonb, target: &Jsonb, at: usize) -> Option<usize> {
    let at = at + (4 - at % 4) % 4;
    if std::ptr::eq(value, target) {
        return Some(at);
    }
    let (mut end, children): (usize, Vec<&Jsonb>) = match value {
        Jsonb::Array(a) => (at + 4 + 4 * a.len(), a.iter().collect()),
        Jsonb::Object(o) => (
            at + 4 + 8 * o.len() + o.iter().map(|(k, _)| k.len()).sum::<usize>(),
            o.iter().map(|(_, v)| v).collect(),
        ),
        _ => return None,
    };
    for v in children {
        if let Some(found) = offset_of(v, target, end) {
            return Some(found);
        }
        end += stored_size(v, end);
    }
    None
}

/// PG `parse_bool`: any unambiguous prefix of true/false/yes/no/on/off, or 1/0.
fn parse_bool(s: &str) -> Option<bool> {
    let s = s.to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let prefix = |w: &str| w.starts_with(&s);
    if prefix("true") || prefix("yes") || s == "on" || s == "1" {
        Some(true)
    } else if prefix("false") || prefix("no") || s == "0" || (s.len() > 1 && prefix("off")) {
        Some(false)
    } else {
        None
    }
}

/// The result of evaluating a path.
pub struct Found<'a> {
    pub items: Vec<Item<'a>>,
    /// An error that `silent` suppressed; `items` holds what was found before it.
    pub suppressed: bool,
    /// Warnings raised on the way, for the caller to report.
    pub warnings: Vec<PgError>,
}

/// Evaluate `path` against `root`. With `silent`, suppressible errors end the sequence quietly.
pub fn execute<'a>(path: &JsonPath, root: Item<'a>, vars: &Vars<'a>, zone: Zone<'_>, encoding: i32, silent: bool) -> Result<Found<'a>> {
    evaluate(path, root, vars, zone, encoding, silent, false)
}

/// Like [`execute`] for callers that only ask whether anything matches: lax mode stops at the
/// first item, so nothing after it can raise. Strict mode still evaluates the whole path.
pub fn execute_exists<'a>(path: &JsonPath, root: Item<'a>, vars: &Vars<'a>, zone: Zone<'_>, encoding: i32, silent: bool) -> Result<Found<'a>> {
    evaluate(path, root, vars, zone, encoding, silent, !path.strict)
}

fn evaluate<'a>(path: &JsonPath, root: Item<'a>, vars: &Vars<'a>, zone: Zone<'_>, encoding: i32, silent: bool, first_only: bool) -> Result<Found<'a>> {
    let mut walker = Walker {
        strict: path.strict,
        root: root.clone(),
        vars,
        zone,
        encoding,
        ignore_structural: false,
        last: None,
        generated: vars.named.len() as i64,
        first_only,
        exists_at: u32::from(first_only),
        quiet: silent,
        warnings: Vec::new(),
        nesting: 0,
    };
    let mut items = Vec::new();
    match walker.eval(&path.expr, &root, &mut items) {
        Ok(()) | Err(Fail::Stop) => Ok(Found { items, suppressed: false, warnings: walker.warnings }),
        Err(Fail::Soft(_)) if silent => Ok(Found { items, suppressed: true, warnings: walker.warnings }),
        Err(Fail::Soft(e) | Fail::Hard(e)) => Err(e),
    }
}
