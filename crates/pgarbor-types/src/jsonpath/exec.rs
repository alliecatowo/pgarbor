//! Path evaluation (PG `jsonpath_exec.c`).
use super::datetime::{Dt, Kind, Zone};
use crate::text::locale::Ctype;
use super::{Arith, Cmp, JsonPath, Method, Node, Step};
use crate::json::Jsonb;
use crate::numeric::{arith, funcs as nfuncs, io as nio, Numeric};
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

    /// Apply `steps` to `item`, depth first. `cur` is the enclosing filter item (`@`).
    fn walk(&mut self, steps: &[Step], item: Item<'a>, cur: &Item<'a>, out: &mut Vec<Item<'a>>, depth: u32) -> Exec<()> {
        let Some((step, rest)) = steps.split_first() else {
            out.push(item);
            return self.halt();
        };
        if depth > MAX_DEPTH {
            return Err(PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").into());
        }
        let unwraps = self.lax()
            && matches!(step, Step::Key(_) | Step::AnyKey | Step::Filter(_) | Step::Method(_))
            && !matches!(step, Step::Method(Method::Type | Method::Size));
        if unwraps && item.array().is_some() {
            // One level only: an array element that is itself an array is not unwrapped again.
            for element in item.elements() {
                self.apply(step, rest, element, cur, out, depth)?;
            }
            return Ok(());
        }
        self.apply(step, rest, item, cur, out, depth)
    }

    fn apply(&mut self, step: &Step, rest: &[Step], item: Item<'a>, cur: &Item<'a>, out: &mut Vec<Item<'a>>, depth: u32) -> Exec<()> {
        let depth = depth + 1;
        match step {
            Step::Key(key) => match item.json() {
                Some(Jsonb::Object(_)) => match item.member(self.encoding, key) {
                    Some(v) => self.walk(rest, v, cur, out, depth)?,
                    None => self.structural(b"2203A", format!("JSON object does not contain key \"{key}\""))?,
                },
                _ => self.structural(b"2203A", "jsonpath member accessor can only be applied to an object")?,
            },
            Step::AnyKey => match item.json() {
                Some(Jsonb::Object(_)) => {
                    for v in item.children() {
                        self.walk(rest, v, cur, out, depth)?;
                    }
                }
                _ => self.structural(b"2203C", "jsonpath wildcard member accessor can only be applied to an object")?,
            },
            Step::AnyArray => {
                if item.array().is_some() {
                    for v in item.elements() {
                        self.walk(rest, v, cur, out, depth)?;
                    }
                } else if self.lax() {
                    self.walk(rest, item, cur, out, depth)?;
                } else {
                    self.structural(b"22039", "jsonpath wildcard array accessor can only be applied to an array")?;
                }
            }
            Step::Index(list) => self.subscript(list, rest, item, cur, out, depth)?,
            Step::Any(first, last) => {
                let saved = self.ignore_structural;
                self.ignore_structural = true;
                let r = self.any(*first, *last, 0, rest, item, cur, out, depth);
                self.ignore_structural = saved;
                r?;
            }
            Step::Filter(p) => {
                if self.test(p, &item)? == Tri::True {
                    self.walk(rest, item, cur, out, depth)?;
                }
            }
            Step::Method(m) => {
                for v in self.method(m, &item)? {
                    self.walk(rest, v, cur, out, depth)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn any(&mut self, first: u32, last: u32, level: u32, rest: &[Step], item: Item<'a>, cur: &Item<'a>, out: &mut Vec<Item<'a>>, depth: u32) -> Exec<()> {
        let container = matches!(item.json(), Some(Jsonb::Array(_) | Jsonb::Object(_)));
        // `**{last}` selects the scalars at the bottom of every branch.
        let selected = if first == u32::MAX { !container && level > 0 } else { level >= first && level <= last };
        if selected {
            match self.walk(rest, item.clone(), cur, out, depth) {
                // PG drops the error of the item `**` starts from when errors are not raised: the
                // search of its descendants replaces that result.
                Err(Fail::Soft(_)) if level == 0 && container && self.quiet => {}
                done => done?,
            }
        }
        if container && level < last {
            if depth > MAX_DEPTH {
                return Err(PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").into());
            }
            for child in item.children() {
                self.any(first, last, level + 1, rest, child, cur, out, depth + 1)?;
            }
        }
        Ok(())
    }

    fn subscript(&mut self, list: &[(Node, Option<Node>)], rest: &[Step], item: Item<'a>, cur: &Item<'a>, out: &mut Vec<Item<'a>>, depth: u32) -> Exec<()> {
        let elements = if item.array().is_some() {
            item.elements()
        } else if self.lax() {
            vec![item]
        } else {
            return self.structural(b"22039", "jsonpath array accessor can only be applied to an array");
        };
        let size = elements.len();
        let saved = self.last;
        for (from, to) in list {
            self.last = Some(size);
            let from = self.index(from, cur);
            let to = match (&from, to) {
                (Ok(_), Some(to)) => Some(self.index(to, cur)),
                _ => None,
            };
            self.last = saved;
            let from = from?;
            let to = to.transpose()?.unwrap_or(from);
            if from < 0 || from > to || to >= size as i64 {
                self.structural(b"22033", "jsonpath array subscript is out of bounds")?;
            }
            let end = to.min(size as i64 - 1);
            let mut i = from.max(0);
            while i <= end {
                if let Some(v) = elements.get(i as usize) {
                    self.walk(rest, v.clone(), cur, out, depth)?;
                }
                i += 1;
            }
        }
        Ok(())
    }

    fn index(&mut self, node: &Node, cur: &Item<'a>) -> Exec<i64> {
        let mut seq = Vec::new();
        self.eval(node, cur, &mut seq)?;
        let n = match seq.as_slice() {
            [one] => one.number(),
            _ => None,
        }
        .ok_or_else(|| soft(b"22033", "jsonpath array subscript is not a single numeric value"))?;
        arith::trunc(n, 0)
            .and_then(|n| nfuncs::to_i32(&n))
            .map(i64::from)
            .map_err(|_| soft(b"22033", "jsonpath array subscript is out of integer range"))
    }

    fn method(&mut self, m: &Method, item: &Item<'a>) -> Exec<Vec<Item<'a>>> {
        let name = m.name();
        let one = |j: Jsonb| Ok(vec![Item::owned(j)]);
        let number = |n: Numeric| one(Jsonb::Number(n));
        let only = |what: &str| soft(b"22036", format!("jsonpath item method .{name}() can only be applied to {what}"));
        let invalid = |arg: &str, ty: &str| {
            soft(b"22036", format!("argument \"{arg}\" of jsonpath item method .{name}() is invalid for type {ty}"))
        };
        let finite = |n: &Numeric| {
            if n.is_finite() {
                Ok(())
            } else {
                Err(soft(b"22036", format!("NaN or Infinity is not allowed for jsonpath item method .{name}()")))
            }
        };
        match m {
            Method::Type => one(Jsonb::String(match item {
                Item::Json(j) => j.type_name().to_string(),
                Item::Datetime(d) => d.type_name().to_string(),
            })),
            Method::Size => match item.array() {
                Some(a) => number(Numeric::from_i64(a.len() as i64)),
                None if self.lax() => number(Numeric::from_i64(1)),
                None => {
                    self.structural(b"22039", format!("jsonpath item method .{name}() can only be applied to an array"))?;
                    Ok(Vec::new())
                }
            },
            Method::Abs | Method::Floor | Method::Ceiling => {
                let n = item.number().ok_or_else(|| only("a numeric value"))?;
                number(match m {
                    Method::Abs => arith::abs(n)?,
                    Method::Floor => arith::floor(n)?,
                    _ => arith::ceil(n)?,
                })
            }
            Method::Double => match item.json() {
                Some(Jsonb::Number(n)) => {
                    let text = nio::format_numeric(n)?;
                    if !text.parse::<f64>().is_ok_and(f64::is_finite) {
                        return Err(invalid(&text, "double precision"));
                    }
                    number(n.clone())
                }
                Some(Jsonb::String(s)) => {
                    let v: f64 = s.trim().parse().map_err(|_| invalid(s, "double precision"))?;
                    if !v.is_finite() {
                        return Err(soft(b"22036", format!("NaN or Infinity is not allowed for jsonpath item method .{name}()")));
                    }
                    number(nfuncs::from_f64(v)?)
                }
                _ => Err(only("a string or numeric value")),
            },
            Method::Number | Method::Decimal(..) => {
                let (mut n, text) = match item.json() {
                    Some(Jsonb::Number(n)) => (n.clone(), nio::format_numeric(n)?),
                    Some(Jsonb::String(s)) => (nio::parse_numeric(s).map_err(|_| invalid(s, "numeric"))?, s.clone()),
                    _ => return Err(only("a string or numeric value")),
                };
                finite(&n)?;
                if let Method::Decimal(Some(precision), scale) = m {
                    let precision = nfuncs::to_i32(precision).map_err(|_| {
                        soft(b"22036", format!("precision of jsonpath item method .{name}() is out of range for type integer"))
                    })?;
                    if !(1..=1000).contains(&precision) {
                        return Err(Fail::Soft(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            format!("NUMERIC precision {precision} must be between 1 and 1000"),
                        )));
                    }
                    let scale = scale.as_ref().map(nfuncs::to_i32).transpose().map_err(|_| {
                        soft(b"22036", format!("scale of jsonpath item method .{name}() is out of range for type integer"))
                    })?;
                    let scale = scale.unwrap_or(0);
                    if !(-1000..=1000).contains(&scale) {
                        return Err(Fail::Soft(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            format!("NUMERIC scale {scale} must be between -1000 and 1000"),
                        )));
                    }
                    let typmod = ((precision << 16) | (scale & 0x7ff)) + 4;
                    n = nio::apply_typmod(n, typmod).map_err(|_| invalid(&text, "numeric"))?;
                }
                number(n)
            }
            Method::BigInt | Method::Integer => {
                let ty = if matches!(m, Method::BigInt) { "bigint" } else { "integer" };
                let v: i64 = match item.json() {
                    Some(Jsonb::Number(n)) => {
                        let text = nio::format_numeric(n)?;
                        arith::round(n, 0).and_then(|r| nfuncs::to_i64(&r)).map_err(|_| invalid(&text, ty))?
                    }
                    Some(Jsonb::String(s)) => s.trim().parse().map_err(|_| invalid(s, ty))?,
                    _ => return Err(only("a string or numeric value")),
                };
                if matches!(m, Method::Integer) && i32::try_from(v).is_err() {
                    let text = match item.string() {
                        Some(s) => s.to_string(),
                        None => v.to_string(),
                    };
                    return Err(invalid(&text, ty));
                }
                number(Numeric::from_i64(v))
            }
            Method::Boolean => match item.json() {
                Some(Jsonb::Bool(b)) => one(Jsonb::Bool(*b)),
                Some(Jsonb::Number(n)) => {
                    let text = nio::format_numeric(n)?;
                    let v: i64 = text.parse().map_err(|_| invalid(&text, "boolean"))?;
                    one(Jsonb::Bool(v != 0))
                }
                Some(Jsonb::String(s)) => one(Jsonb::Bool(parse_bool(s).ok_or_else(|| invalid(s, "boolean"))?)),
                _ => Err(only("a boolean, string, or numeric value")),
            },
            Method::StringOf => match item {
                Item::Datetime(d) => one(Jsonb::String(d.format()?)),
                Item::Json(j) => match j.as_ref() {
                    Jsonb::String(s) => one(Jsonb::String(s.clone())),
                    Jsonb::Number(n) => one(Jsonb::String(nio::format_numeric(n)?)),
                    Jsonb::Bool(b) => one(Jsonb::String(b.to_string())),
                    _ => Err(only("a boolean, string, numeric, or datetime value")),
                },
            },
            Method::KeyValue => self.keyvalue(item),
            Method::Datetime(template) => {
                let s = item.string().ok_or_else(|| {
                    soft(b"22031", format!("jsonpath item method .{name}() can only be applied to a string"))
                })?;
                if let Some(template) = template {
                    let dt = Dt::parse_template(s, template).map_err(Fail::Soft)?;
                    return Ok(vec![Item::Datetime(dt)]);
                }
                let dt = Dt::parse(s).ok_or_else(|| {
                    Fail::Soft(
                        PgError::new(SqlState(*b"22007"), format!("datetime format is not recognized: \"{s}\""))
                            .with_hint("Use a datetime template argument to specify the input data format."),
                    )
                });
                Ok(vec![Item::Datetime(dt.map_err(|e| recode(e, b"22031"))?)])
            }
            Method::Date | Method::Time(_) | Method::TimeTz(_) | Method::Timestamp(_) | Method::TimestampTz(_) => {
                let (kind, precision) = match m {
                    Method::Date => (Kind::Date, None),
                    Method::Time(p) => (Kind::Time, p.as_ref()),
                    Method::TimeTz(p) => (Kind::TimeTz, p.as_ref()),
                    Method::Timestamp(p) => (Kind::Timestamp, p.as_ref()),
                    Method::TimestampTz(p) => (Kind::TimestampTz, p.as_ref()),
                    _ => return Err(PgError::internal("jsonpath: not a datetime method").into()),
                };
                let s = item.string().ok_or_else(|| {
                    soft(b"22031", format!("jsonpath item method .{name}() can only be applied to a string"))
                })?;
                let unrecognized = || soft(b"22031", format!("{name} format is not recognized: \"{s}\""));
                let parsed = Dt::parse(s).ok_or_else(unrecognized)?;
                let dt = parsed.cast(kind, &self.zone)?.ok_or_else(unrecognized)?;
                let Some(precision) = precision else { return Ok(vec![Item::Datetime(dt)]) };
                let precision = nfuncs::to_i32(precision).map_err(|_| {
                    soft(b"22031", format!("time precision of jsonpath item method .{name}() is out of range for type integer"))
                })?;
                // Dates take no precision, so the kinds here are those with a type modifier.
                let oid = match kind {
                    Kind::Time => crate::oids::TIME,
                    Kind::TimeTz => crate::oids::TIMETZ,
                    Kind::Timestamp => crate::oids::TIMESTAMP,
                    _ => crate::oids::TIMESTAMPTZ,
                };
                let (precision, warnings) = crate::typmod::typmod_in(oid, &[precision])?;
                self.warnings.extend(warnings);
                Ok(vec![Item::Datetime(dt.round(precision.unsigned_abs()))])
            }
        }
    }

    fn keyvalue(&mut self, item: &Item<'a>) -> Exec<Vec<Item<'a>>> {
        let Some(Jsonb::Object(pairs)) = item.json() else {
            return Err(soft(b"2203C", "jsonpath item method .keyvalue() can only be applied to an object"));
        };
        let id = self.object_id(item);
        self.generated += 1;
        Ok(pairs
            .iter()
            .map(|(k, v)| {
                Item::owned(Jsonb::object_from_pairs(vec![
                    ("key".to_string(), Jsonb::String(k.clone())),
                    ("value".to_string(), v.clone()),
                    ("id".to_string(), Jsonb::Number(Numeric::from_i64(id))),
                ]))
            })
            .collect())
    }

    /// PG's `.keyvalue()` id: the object's byte offset inside the binary jsonb of the document (or
    /// variable) that contains it, plus 10^10 times that base's number.
    fn object_id(&self, item: &Item<'a>) -> i64 {
        const BASE: i64 = 10_000_000_000;
        let Item::Json(Cow::Borrowed(target)) = item else { return self.generated * BASE };
        if let Item::Json(root) = &self.root {
            if let Some(offset) = offset_of(root, target, 0) {
                return offset as i64;
            }
        }
        for (i, (_, v)) in self.vars.named.iter().enumerate() {
            if let Item::Json(base) = v {
                if let Some(offset) = offset_of(base, target, 0) {
                    return (i as i64 + 1) * BASE + offset as i64;
                }
            }
        }
        0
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
