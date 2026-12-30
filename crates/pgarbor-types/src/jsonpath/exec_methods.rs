//! Step traversal and item method evaluation for jsonpath (PG `jsonpath_exec.c`).

use super::super::datetime::{Dt, Kind};
use super::super::{Method, Node, Step};
use super::{offset_of, parse_bool, recode, soft, Exec, Fail, Item, Tri, Walker, MAX_DEPTH};
use crate::json::Jsonb;
use crate::numeric::{arith, funcs as nfuncs, io as nio, Numeric};
use pgarbor_common::{PgError, SqlState};
use std::borrow::Cow;

#[derive(Clone, Copy)]
struct AnyRange {
    first: u32,
    last: u32,
    level: u32,
}

impl<'v, 'a> Walker<'v, 'a> {
    /// Apply `steps` to `item`, depth first. `cur` is the enclosing filter item (`@`).
    pub(super) fn walk(&mut self, steps: &[Step], item: Item<'a>, cur: &Item<'a>, out: &mut Vec<Item<'a>>, depth: u32) -> Exec<()> {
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
                let r = self.any(AnyRange { first: *first, last: *last, level: 0 }, rest, item, cur, out, depth);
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

    fn any(&mut self, range: AnyRange, rest: &[Step], item: Item<'a>, cur: &Item<'a>, out: &mut Vec<Item<'a>>, depth: u32) -> Exec<()> {
        let AnyRange { first, last, level } = range;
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
                self.any(AnyRange { level: level + 1, ..range }, rest, child, cur, out, depth + 1)?;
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
                    let dt = Dt::parse_template_in(s, template, self.zone.io.timezone_abbreviations)
                        .map_err(Fail::Soft)?;
                    return Ok(vec![Item::Datetime(dt)]);
                }
                let dt = Dt::parse_in(s, self.zone.io.timezone_abbreviations).ok_or_else(|| {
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
                let parsed = Dt::parse_in(s, self.zone.io.timezone_abbreviations).ok_or_else(unrecognized)?;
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
        if let Item::Json(root) = &self.root
            && let Some(offset) = offset_of(root, target, 0) {
                return offset as i64;
            }
        for (i, (_, v)) in self.vars.named.iter().enumerate() {
            if let Item::Json(base) = v
                && let Some(offset) = offset_of(base, target, 0) {
                    return (i as i64 + 1) * BASE + offset as i64;
                }
        }
        0
    }
}
