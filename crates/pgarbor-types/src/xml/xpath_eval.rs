use super::super::parser::{Doc, Kind, NodeId, XML_NS};
use super::{
    format_number, namespaces, parse_number, round, string_value, Axis, Error, Expr, NodeRef,
    Start, Step, Test, Value, XPath, ARITY, WRONG_TYPE,
};

/// An evaluation over one document.
pub struct Evaluator<'a> {
    pub doc: &'a Doc,
    /// (prefix, URI) pairs the caller declared.
    pub namespaces: &'a [(String, String)],
}

struct Context {
    node: NodeRef,
    position: usize,
    size: usize,
}

impl Evaluator<'_> {
    pub fn evaluate(&self, path: &XPath, node: NodeRef) -> Result<Value, Error> {
        self.eval(&path.0, &Context { node, position: 1, size: 1 })
    }

    pub fn to_string(&self, v: &Value) -> String {
        match v {
            Value::Nodes(n) => n.first().map(|&n| string_value(self.doc, n)).unwrap_or_default(),
            Value::Bool(b) => b.to_string(),
            Value::Num(n) => format_number(*n),
            Value::Str(s) => s.clone(),
        }
    }

    pub fn to_bool(v: &Value) -> bool {
        match v {
            Value::Nodes(n) => !n.is_empty(),
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
        }
    }

    pub fn to_number(&self, v: &Value) -> f64 {
        match v {
            Value::Bool(b) => f64::from(u8::from(*b)),
            Value::Num(n) => *n,
            _ => parse_number(&self.to_string(v)),
        }
    }

    fn eval(&self, e: &Expr, ctx: &Context) -> Result<Value, Error> {
        Ok(match e {
            Expr::Literal(s) => Value::Str(s.clone()),
            Expr::Number(n) => Value::Num(*n),
            Expr::Variable => return Err(Error::Eval("Undefined variable")),
            Expr::Negate(x) => Value::Num(-self.to_number(&self.eval(x, ctx)?)),
            Expr::Binary(op, a, b) => self.binary(op, a, b, ctx)?,
            Expr::Call(prefix, name, args) => self.call(prefix.as_deref(), name, args, ctx)?,
            Expr::Path(start, steps) => {
                let mut nodes = match start {
                    Start::Root => vec![NodeRef::node(0)],
                    Start::Context => vec![ctx.node],
                    Start::Expr(primary, predicates) => match self.eval(primary, ctx)? {
                        Value::Nodes(mut nodes) => {
                            for p in predicates {
                                nodes = self.filter(nodes, p)?;
                            }
                            nodes
                        }
                        _ => return Err(WRONG_TYPE),
                    },
                };
                for step in steps {
                    let mut next = Vec::new();
                    for &n in &nodes {
                        let mut found = self.axis(step.axis, n);
                        let mut kept = Vec::with_capacity(found.len());
                        for c in found.drain(..) {
                            if self.matches(step, c)? {
                                kept.push(c);
                            }
                        }
                        for p in &step.predicates {
                            kept = self.filter(kept, p)?;
                        }
                        next.append(&mut kept);
                        if next.len() > 1_000_000 {
                            next.sort_unstable();
                            next.dedup();
                        }
                    }
                    next.sort_unstable();
                    next.dedup();
                    nodes = next;
                }
                Value::Nodes(nodes)
            }
        })
    }

    /// Apply a predicate; `nodes` are in the order positions count.
    fn filter(&self, nodes: Vec<NodeRef>, predicate: &Expr) -> Result<Vec<NodeRef>, Error> {
        let size = nodes.len();
        let mut out = Vec::new();
        for (i, node) in nodes.into_iter().enumerate() {
            let keep = match self.eval(predicate, &Context { node, position: i + 1, size })? {
                Value::Num(n) => n == (i + 1) as f64,
                v => Self::to_bool(&v),
            };
            if keep {
                out.push(node);
            }
        }
        Ok(out)
    }

    fn parent(&self, n: NodeRef) -> Option<NodeRef> {
        if n.ns > 0 {
            Some(NodeRef::node(n.id))
        } else {
            self.doc.nodes[n.id].parent.map(NodeRef::node)
        }
    }

    fn descendants(&self, id: NodeId, out: &mut Vec<NodeRef>) {
        let mut stack: Vec<NodeId> = self.doc.nodes[id].children.iter().rev().copied().collect();
        while let Some(c) = stack.pop() {
            out.push(NodeRef::node(c));
            stack.extend(self.doc.nodes[c].children.iter().rev());
        }
    }

    fn siblings(&self, n: NodeRef) -> (&[NodeId], &[NodeId]) {
        let none: (&[NodeId], &[NodeId]) = (&[], &[]);
        if n.ns > 0 || self.doc.nodes[n.id].kind == Kind::Attribute {
            return none;
        }
        let Some(parent) = self.doc.nodes[n.id].parent else { return none };
        let children = &self.doc.nodes[parent].children;
        match children.binary_search(&n.id) {
            Ok(i) => (&children[..i], &children[i + 1..]),
            Err(_) => none,
        }
    }

    /// The nodes along an axis, nearest first.
    fn axis(&self, axis: Axis, n: NodeRef) -> Vec<NodeRef> {
        let node = &self.doc.nodes[n.id];
        let element = n.ns == 0 && node.kind == Kind::Element;
        let mut out = Vec::new();
        match axis {
            Axis::CurrentNode => out.push(n),
            Axis::Child if n.ns == 0 => out.extend(node.children.iter().map(|&c| NodeRef::node(c))),
            Axis::Descendant | Axis::DescendantOrSelf => {
                if axis == Axis::DescendantOrSelf {
                    out.push(n);
                }
                if n.ns == 0 {
                    self.descendants(n.id, &mut out);
                }
            }
            Axis::Parent => out.extend(self.parent(n)),
            Axis::Ancestor | Axis::AncestorOrSelf => {
                if axis == Axis::AncestorOrSelf {
                    out.push(n);
                }
                let mut at = self.parent(n);
                while let Some(p) = at {
                    out.push(p);
                    at = self.parent(p);
                }
            }
            Axis::Attribute if element => out.extend(node.attrs.iter().map(|&c| NodeRef::node(c))),
            Axis::Namespace if element => {
                out.extend((0..namespaces(self.doc, n.id).len()).map(|i| NodeRef { id: n.id, ns: i + 1 }));
            }
            Axis::FollowingSibling => out.extend(self.siblings(n).1.iter().map(|&c| NodeRef::node(c))),
            Axis::PrecedingSibling => out.extend(self.siblings(n).0.iter().rev().map(|&c| NodeRef::node(c))),
            Axis::Following => {
                let mut at = Some(n);
                while let Some(here) = at {
                    for &s in self.siblings(here).1 {
                        out.push(NodeRef::node(s));
                        self.descendants(s, &mut out);
                    }
                    at = self.parent(here);
                }
            }
            Axis::Preceding => {
                let mut at = Some(n);
                while let Some(here) = at {
                    for &s in self.siblings(here).0.iter().rev() {
                        let mut below = vec![NodeRef::node(s)];
                        self.descendants(s, &mut below);
                        out.extend(below.into_iter().rev());
                    }
                    at = self.parent(here);
                }
            }
            _ => {}
        }
        out.retain(|c| c.ns > 0 || self.doc.nodes[c.id].kind != Kind::Doctype);
        out
    }

    fn resolve(&self, prefix: &str) -> Result<&str, Error> {
        if prefix == "xml" {
            return Ok(XML_NS);
        }
        self.namespaces
            .iter()
            .find(|(p, _)| p == prefix)
            .map(|(_, u)| u.as_str())
            .ok_or(Error::Eval("Undefined namespace prefix"))
    }

    fn matches(&self, step: &Step, n: NodeRef) -> Result<bool, Error> {
        let node = &self.doc.nodes[n.id];
        let kind = |k: Kind| n.ns == 0 && node.kind == k;
        Ok(match &step.test {
            Test::Node => true,
            Test::Text => n.ns == 0 && matches!(node.kind, Kind::Text | Kind::CData),
            Test::Comment => kind(Kind::Comment),
            Test::Pi(target) => kind(Kind::Pi) && target.as_ref().is_none_or(|t| *t == node.name),
            Test::Name(prefix, local) => {
                if step.axis == Axis::Namespace {
                    return Ok(local == "*"
                        || namespaces(self.doc, n.id).get(n.ns - 1).is_some_and(|(p, _)| p == local));
                }
                let principal = if step.axis == Axis::Attribute { Kind::Attribute } else { Kind::Element };
                if !kind(principal) {
                    return Ok(false);
                }
                match prefix {
                    Some(p) => {
                        let uri = self.resolve(p)?;
                        node.uri == uri && (local == "*" || node.name == *local)
                    }
                    None => local == "*" || (node.uri.is_empty() && node.name == *local),
                }
            }
        })
    }

    fn compare(&self, op: &str, a: &Value, b: &Value) -> bool {
        let numbers = |x: f64, y: f64| match op {
            "=" => x == y,
            "!=" => x != y,
            "<" => x < y,
            "<=" => x <= y,
            ">" => x > y,
            _ => x >= y,
        };
        let equality = matches!(op, "=" | "!=");
        let strings = |x: &str, y: &str| {
            if equality {
                (x == y) == (op == "=")
            } else {
                numbers(parse_number(x), parse_number(y))
            }
        };
        match (a, b) {
            (Value::Nodes(x), Value::Nodes(y)) => {
                let y: Vec<String> = y.iter().map(|&n| string_value(self.doc, n)).collect();
                x.iter().any(|&n| {
                    let s = string_value(self.doc, n);
                    y.iter().any(|t| strings(&s, t))
                })
            }
            (Value::Nodes(_), Value::Bool(v)) => numbers(f64::from(u8::from(Self::to_bool(a))), f64::from(u8::from(*v))),
            (Value::Bool(v), Value::Nodes(_)) => numbers(f64::from(u8::from(*v)), f64::from(u8::from(Self::to_bool(b)))),
            (Value::Nodes(x), other) => x.iter().any(|&n| {
                let s = string_value(self.doc, n);
                match other {
                    Value::Str(t) => strings(&s, t),
                    _ => numbers(parse_number(&s), self.to_number(other)),
                }
            }),
            (other, Value::Nodes(y)) => y.iter().any(|&n| {
                let s = string_value(self.doc, n);
                match other {
                    Value::Str(t) => strings(t, &s),
                    _ => numbers(self.to_number(other), parse_number(&s)),
                }
            }),
            _ if equality => {
                if matches!(a, Value::Bool(_)) || matches!(b, Value::Bool(_)) {
                    (Self::to_bool(a) == Self::to_bool(b)) == (op == "=")
                } else if matches!(a, Value::Num(_)) || matches!(b, Value::Num(_)) {
                    numbers(self.to_number(a), self.to_number(b))
                } else {
                    strings(&self.to_string(a), &self.to_string(b))
                }
            }
            _ => numbers(self.to_number(a), self.to_number(b)),
        }
    }

    fn binary(&self, op: &str, a: &Expr, b: &Expr, ctx: &Context) -> Result<Value, Error> {
        let left = self.eval(a, ctx)?;
        if op == "or" || op == "and" {
            let l = Self::to_bool(&left);
            if l == (op == "or") {
                return Ok(Value::Bool(l));
            }
            return Ok(Value::Bool(Self::to_bool(&self.eval(b, ctx)?)));
        }
        let right = self.eval(b, ctx)?;
        Ok(match op {
            "|" => match (left, right) {
                (Value::Nodes(mut x), Value::Nodes(y)) => {
                    x.extend(y);
                    x.sort_unstable();
                    x.dedup();
                    Value::Nodes(x)
                }
                _ => return Err(WRONG_TYPE),
            },
            "+" => Value::Num(self.to_number(&left) + self.to_number(&right)),
            "-" => Value::Num(self.to_number(&left) - self.to_number(&right)),
            "*" => Value::Num(self.to_number(&left) * self.to_number(&right)),
            "div" => Value::Num(self.to_number(&left) / self.to_number(&right)),
            "mod" => Value::Num(self.to_number(&left) % self.to_number(&right)),
            _ => Value::Bool(self.compare(op, &left, &right)),
        })
    }

    fn call(&self, prefix: Option<&str>, name: &str, args: &[Expr], ctx: &Context) -> Result<Value, Error> {
        if prefix.is_some() {
            return Err(Error::Eval("Unregistered function"));
        }
        let (min, max) = match name {
            "last" | "position" | "true" | "false" => (0, 0),
            "local-name" | "namespace-uri" | "name" | "string" | "string-length" | "normalize-space" | "number" => (0, 1),
            "count" | "id" | "boolean" | "not" | "lang" | "sum" | "floor" | "ceiling" | "round" => (1, 1),
            "starts-with" | "contains" | "substring-before" | "substring-after" => (2, 2),
            "substring" => (2, 3),
            "translate" => (3, 3),
            "concat" => (2, usize::MAX),
            _ => return Err(Error::Eval("Unregistered function")),
        };
        if args.len() < min || args.len() > max {
            return Err(ARITY);
        }
        let values = args.iter().map(|a| self.eval(a, ctx)).collect::<Result<Vec<_>, _>>()?;
        let context = || Value::Nodes(vec![ctx.node]);
        let s = |i: usize| values.get(i).map(|v| self.to_string(v)).unwrap_or_default();
        let subject = || values.first().cloned().unwrap_or_else(context);
        let nodes = |v: &Value| match v {
            Value::Nodes(n) => Ok(n.clone()),
            _ => Err(WRONG_TYPE),
        };
        Ok(match name {
            "last" => Value::Num(ctx.size as f64),
            "position" => Value::Num(ctx.position as f64),
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            "count" => Value::Num(nodes(&subject())?.len() as f64),
            "sum" => Value::Num(nodes(&subject())?.iter().map(|&n| parse_number(&string_value(self.doc, n))).sum()),
            "local-name" | "namespace-uri" | "name" => {
                let first = nodes(&subject())?.first().copied();
                Value::Str(match first {
                    None => String::new(),
                    Some(n) if n.ns > 0 => match name {
                        "namespace-uri" => String::new(),
                        _ => namespaces(self.doc, n.id).into_iter().nth(n.ns - 1).map(|(p, _)| p).unwrap_or_default(),
                    },
                    Some(n) => {
                        let node = &self.doc.nodes[n.id];
                        match (name, &node.kind) {
                            ("namespace-uri", Kind::Element | Kind::Attribute) => node.uri.clone(),
                            ("local-name", Kind::Element | Kind::Attribute | Kind::Pi) => node.name.clone(),
                            ("name", Kind::Element | Kind::Attribute | Kind::Pi) => node.qname(),
                            _ => String::new(),
                        }
                    }
                })
            }
            "id" => {
                let wanted: Vec<String> = match &values[0] {
                    Value::Nodes(n) => n.iter().map(|&n| string_value(self.doc, n)).collect(),
                    v => vec![self.to_string(v)],
                };
                let wanted: Vec<&str> = wanted.iter().flat_map(|w| w.split_ascii_whitespace()).collect();
                let mut found = Vec::new();
                for (i, node) in self.doc.nodes.iter().enumerate() {
                    if node.kind == Kind::Attribute && node.uri == XML_NS && node.name == "id" && wanted.contains(&node.value.as_str()) {
                        found.extend(self.parent(NodeRef::node(i)));
                    }
                }
                Value::Nodes(found)
            }
            "string" => Value::Str(self.to_string(&subject())),
            "concat" => Value::Str((0..values.len()).map(s).collect()),
            "starts-with" => Value::Bool(s(0).starts_with(&s(1))),
            "contains" => Value::Bool(s(0).contains(&s(1))),
            "substring-before" => {
                let (a, b) = (s(0), s(1));
                Value::Str(a.find(&b).map(|i| a[..i].to_string()).unwrap_or_default())
            }
            "substring-after" => {
                let (a, b) = (s(0), s(1));
                Value::Str(a.find(&b).map(|i| a[i + b.len()..].to_string()).unwrap_or_default())
            }
            "substring" => {
                let start = round(self.to_number(&values[1]));
                let end = values.get(2).map_or(f64::INFINITY, |v| start + round(self.to_number(v)));
                Value::Str(
                    s(0).chars()
                        .enumerate()
                        .filter(|(i, _)| {
                            let p = (i + 1) as f64;
                            p >= start && p < end
                        })
                        .map(|(_, c)| c)
                        .collect(),
                )
            }
            "string-length" => Value::Num(self.to_string(&subject()).chars().count() as f64),
            "normalize-space" => Value::Str(
                self.to_string(&subject())
                    .split([' ', '\t', '\r', '\n'])
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            "translate" => {
                let from: Vec<char> = s(1).chars().collect();
                let to: Vec<char> = s(2).chars().collect();
                Value::Str(
                    s(0).chars()
                        .filter_map(|c| match from.iter().position(|&f| f == c) {
                            Some(i) => to.get(i).copied(),
                            None => Some(c),
                        })
                        .collect(),
                )
            }
            "boolean" => Value::Bool(Self::to_bool(&values[0])),
            "not" => Value::Bool(!Self::to_bool(&values[0])),
            "lang" => {
                let wanted = s(0).to_ascii_lowercase();
                let mut at = Some(ctx.node);
                let mut found = false;
                while let Some(n) = at {
                    let lang = self.doc.nodes[n.id].attrs.iter().map(|&a| &self.doc.nodes[a]).find(|a| a.uri == XML_NS && a.name == "lang");
                    if let Some(a) = lang {
                        let v = a.value.to_ascii_lowercase();
                        found = v == wanted || v.strip_prefix(&wanted).is_some_and(|r| r.starts_with('-'));
                        break;
                    }
                    at = self.parent(n);
                }
                Value::Bool(found)
            }
            "number" => Value::Num(self.to_number(&subject())),
            "floor" => Value::Num(self.to_number(&values[0]).floor()),
            "ceiling" => Value::Num(self.to_number(&values[0]).ceil()),
            _ => Value::Num(round(self.to_number(&values[0]))),
        })
    }
}
