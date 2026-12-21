//! Text and binary I/O.
use super::ops::{self, box_from};
use super::{Geo, Point};
use crate::context::IoCtx;
use crate::datum::{Datum, TypeId, type_mismatch};
use crate::io::invalid_binary;
use crate::oids;
use crate::scalar::float::{format_float8, parse_float8};
use pgarbor_common::{PgError, Result, SqlState};

/// A cursor over one input literal; errors quote the whole literal and name its type.
struct Input<'a> {
    s: &'a str,
    pos: usize,
    type_name: &'static str,
}

impl Input<'_> {
    fn bad(&self) -> PgError {
        crate::io::invalid_input_syntax(self.type_name, self.s)
    }

    fn peek_at(&self, pos: usize) -> u8 {
        self.s.as_bytes().get(pos).copied().unwrap_or(0)
    }

    fn peek(&self) -> u8 {
        self.peek_at(self.pos)
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.peek() == c;
        if found {
            self.pos += 1;
        }
        found
    }

    fn expect(&mut self, c: u8) -> Result<()> {
        if self.eat(c) { Ok(()) } else { Err(self.bad()) }
    }

    fn after_space(&self, mut pos: usize) -> usize {
        while matches!(self.peek_at(pos), b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
            pos += 1;
        }
        pos
    }

    fn space(&mut self) {
        self.pos = self.after_space(self.pos);
    }

    fn end(&self) -> Result<()> {
        if self.pos == self.s.len() { Ok(()) } else { Err(self.bad()) }
    }

    /// One float8, with surrounding white space: the longest prefix `strtod` would take.
    fn float(&mut self) -> Result<f64> {
        self.space();
        let start = self.pos;
        let b = self.s.as_bytes();
        let mut i = start;
        if matches!(self.peek_at(i), b'+' | b'-') {
            i += 1;
        }
        let word = ["infinity", "inf", "nan"]
            .into_iter()
            .find(|w| b.get(i..i + w.len()).is_some_and(|t| t.eq_ignore_ascii_case(w.as_bytes())));
        if let Some(w) = word {
            i += w.len();
        } else {
            let mut digits = 0;
            while self.peek_at(i).is_ascii_digit() {
                i += 1;
                digits += 1;
            }
            if self.peek_at(i) == b'.' {
                i += 1;
                while self.peek_at(i).is_ascii_digit() {
                    i += 1;
                    digits += 1;
                }
            }
            if digits == 0 {
                return Err(self.bad());
            }
            if matches!(self.peek_at(i), b'e' | b'E') {
                let mut j = i + 1;
                if matches!(self.peek_at(j), b'+' | b'-') {
                    j += 1;
                }
                if self.peek_at(j).is_ascii_digit() {
                    while self.peek_at(j).is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
        }
        let token = self.s.get(start..i).ok_or_else(|| self.bad())?;
        let value = parse_float8(token)?;
        self.pos = i;
        self.space();
        Ok(value)
    }

    /// `x,y` or `(x,y)`.
    fn pair(&mut self) -> Result<Point> {
        self.space();
        let delimited = self.eat(b'(');
        let x = self.float()?;
        self.expect(b',')?;
        let y = self.float()?;
        if delimited {
            self.expect(b')')?;
            self.space();
        }
        Ok(Point { x, y })
    }

    /// Number of points implied by the comma count; `None` if it cannot be a point list.
    fn pair_count(&self) -> Option<usize> {
        let commas = self.s.bytes().filter(|c| *c == b',').count();
        (commas % 2 == 1).then_some(commas.div_ceil(2))
    }

    /// A list of `n` points, optionally wrapped in `[...]` (open, when allowed) or `(...)`.
    /// Returns the points and whether the list was written open.
    fn path(&mut self, open_allowed: bool, n: usize) -> Result<(Vec<Point>, bool)> {
        self.space();
        let mut depth = 0;
        let open = self.peek() == b'[';
        if open {
            if !open_allowed {
                return Err(self.bad());
            }
            depth = 1;
            self.pos += 1;
        } else if self.peek() == b'(' {
            let next = self.after_space(self.pos + 1);
            if self.peek_at(next) == b'(' {
                depth = 1;
                self.pos = next;
            } else if self.s.rfind('(') == Some(self.pos) {
                depth = 1;
                self.pos += 1;
            }
        }
        let mut points = Vec::new();
        for _ in 0..n {
            points.push(self.pair()?);
            self.eat(b',');
        }
        while depth > 0 {
            if self.peek() == b')' || (self.peek() == b']' && open && depth == 1) {
                depth -= 1;
                self.pos += 1;
                self.space();
            } else {
                return Err(self.bad());
            }
        }
        Ok((points, open))
    }

    /// Exactly two points written as a segment.
    fn two_points(&mut self, open_allowed: bool) -> Result<[Point; 2]> {
        let (points, _) = self.path(open_allowed, 2)?;
        match points.as_slice() {
            [a, b] => Ok([*a, *b]),
            _ => Err(self.bad()),
        }
    }
}

fn line_input(input: &mut Input<'_>) -> Result<Geo> {
    let line_error = |message: &str| PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, message);
    input.space();
    if input.eat(b'{') {
        let a = input.float()?;
        input.expect(b',')?;
        let b = input.float()?;
        input.expect(b',')?;
        let c = input.float()?;
        input.expect(b'}')?;
        input.space();
        input.end()?;
        if super::math::fzero(a) && super::math::fzero(b) {
            return Err(line_error("invalid line specification: A and B cannot both be zero"));
        }
        return Ok(Geo::Line { a, b, c });
    }
    let [p, q] = input.two_points(true)?;
    input.end()?;
    if ops::point_eq(p, q) {
        return Err(line_error("invalid line specification: must be two distinct points"));
    }
    ops::line_through(p, q)
}

fn circle_input(input: &mut Input<'_>) -> Result<Geo> {
    input.space();
    let mut depth = 0;
    if input.eat(b'<') {
        depth = 1;
    } else if input.peek() == b'(' {
        let next = input.after_space(input.pos + 1);
        if input.peek_at(next) == b'(' {
            depth = 1;
            input.pos = next;
        }
    }
    let center = input.pair()?;
    input.eat(b',');
    let radius = input.float()?;
    if radius < 0.0 {
        return Err(input.bad());
    }
    while depth > 0 {
        if input.peek() == b'>' || (input.peek() == b')' && depth == 1) {
            depth -= 1;
            input.pos += 1;
            input.space();
        } else {
            return Err(input.bad());
        }
    }
    input.end()?;
    Ok(Geo::Circle { center, radius })
}

fn type_name(oid: pgarbor_common::Oid) -> Result<&'static str> {
    Ok(match oid {
        oids::POINT => "point",
        oids::LINE => "line",
        oids::LSEG => "lseg",
        oids::BOX => "box",
        oids::PATH => "path",
        oids::POLYGON => "polygon",
        oids::CIRCLE => "circle",
        _ => return Err(PgError::internal(format!("type {oid} is not geometric"))),
    })
}

/// `point_in`, `line_in`, ... selected by the type OID.
pub fn input(ty: TypeId, s: &str) -> Result<Datum> {
    // PG strings cannot hold NUL.
    let s = s.split('\0').next().unwrap_or_default();
    let mut input = Input { s, pos: 0, type_name: type_name(ty.oid)? };
    let value = match ty.oid {
        oids::POINT => {
            let p = input.pair()?;
            input.end()?;
            Geo::Point(p)
        }
        oids::LSEG => {
            let points = input.two_points(true)?;
            input.end()?;
            Geo::Lseg(points)
        }
        oids::BOX => {
            let [p, q] = input.two_points(false)?;
            input.end()?;
            Geo::Box(box_from(p, q))
        }
        oids::LINE => line_input(&mut input)?,
        oids::PATH => {
            let n = input.pair_count().ok_or_else(|| input.bad())?;
            input.space();
            // One extra parenthesis may wrap the whole path.
            let mut depth = 0;
            if input.peek() == b'(' && input.peek_at(input.after_space(input.pos + 1)) == b'(' {
                input.pos += 1;
                depth = 1;
            }
            let (points, open) = input.path(true, n)?;
            if depth == 1 {
                input.expect(b')')?;
                input.space();
            }
            input.end()?;
            Geo::Path { closed: !open, points }
        }
        oids::POLYGON => {
            let n = input.pair_count().ok_or_else(|| input.bad())?;
            let (points, _) = input.path(false, n)?;
            input.end()?;
            Geo::Polygon(points)
        }
        _ => circle_input(&mut input)?,
    };
    Ok(Datum::Geo(Box::new(value)))
}

pub(super) fn value(d: &Datum) -> Result<&Geo> {
    match d {
        Datum::Geo(g) => Ok(g),
        _ => Err(type_mismatch("geometric value", d)),
    }
}

/// The type's output function under the session's `extra_float_digits`.
pub fn output(ctx: &IoCtx, d: &Datum) -> Result<String> {
    let digits = ctx.config.extra_float_digits;
    let float = |v: f64| format_float8(v, digits);
    let pair = |p: &Point| -> Result<String> { Ok(format!("({},{})", float(p.x)?, float(p.y)?)) };
    let list = |points: &[Point]| -> Result<String> {
        let parts: Result<Vec<String>> = points.iter().map(pair).collect();
        Ok(parts?.join(","))
    };
    Ok(match value(d)? {
        Geo::Point(p) => pair(p)?,
        Geo::Line { a, b, c } => format!("{{{},{},{}}}", float(*a)?, float(*b)?, float(*c)?),
        Geo::Lseg(points) => format!("[{}]", list(points)?),
        Geo::Box(b) => list(&[b.high, b.low])?,
        Geo::Path { closed: true, points } => format!("({})", list(points)?),
        Geo::Path { closed: false, points } => format!("[{}]", list(points)?),
        Geo::Polygon(points) => format!("({})", list(points)?),
        Geo::Circle { center, radius } => format!("<{},{}>", pair(center)?, float(*radius)?),
    })
}

struct Binary<'a> {
    buf: &'a [u8],
}

impl Binary<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let Some((head, rest)) = self.buf.split_first_chunk::<N>() else {
            return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
        };
        self.buf = rest;
        Ok(*head)
    }

    fn float(&mut self) -> Result<f64> {
        Ok(f64::from_bits(u64::from_be_bytes(self.take()?)))
    }

    fn point(&mut self) -> Result<Point> {
        Ok(Point { x: self.float()?, y: self.float()? })
    }

    fn points(&mut self, type_name: &str) -> Result<Vec<Point>> {
        let n = i32::from_be_bytes(self.take()?);
        if n <= 0 || n as usize > self.buf.len() / 16 {
            return Err(PgError::new(
                SqlState::INVALID_BINARY_REPRESENTATION,
                format!("invalid number of points in external \"{type_name}\" value"),
            ));
        }
        (0..n).map(|_| self.point()).collect()
    }
}

/// The type's receive function.
pub fn recv(ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let name = type_name(ty.oid)?;
    let mut input = Binary { buf };
    let value = match ty.oid {
        oids::POINT => Geo::Point(input.point()?),
        oids::LSEG => Geo::Lseg([input.point()?, input.point()?]),
        oids::BOX => Geo::Box(box_from(input.point()?, input.point()?)),
        oids::LINE => {
            let (a, b, c) = (input.float()?, input.float()?, input.float()?);
            if super::math::fzero(a) && super::math::fzero(b) {
                return Err(PgError::new(
                    SqlState::INVALID_BINARY_REPRESENTATION,
                    "invalid line specification: A and B cannot both be zero",
                ));
            }
            Geo::Line { a, b, c }
        }
        oids::PATH => {
            let closed = input.take::<1>()? != [0];
            Geo::Path { closed, points: input.points(name)? }
        }
        oids::POLYGON => Geo::Polygon(input.points(name)?),
        _ => {
            let center = input.point()?;
            let radius = input.float()?;
            if radius < 0.0 {
                return Err(PgError::new(
                    SqlState::INVALID_BINARY_REPRESENTATION,
                    "invalid radius in external \"circle\" value",
                ));
            }
            Geo::Circle { center, radius }
        }
    };
    if !input.buf.is_empty() {
        return Err(invalid_binary(""));
    }
    Ok(Datum::Geo(Box::new(value)))
}

/// The type's send function.
pub fn send(d: &Datum) -> Result<Vec<u8>> {
    fn float(out: &mut Vec<u8>, v: f64) {
        out.extend_from_slice(&v.to_bits().to_be_bytes());
    }
    fn points(out: &mut Vec<u8>, points: &[Point]) {
        for p in points {
            float(out, p.x);
            float(out, p.y);
        }
    }
    fn counted(out: &mut Vec<u8>, list: &[Point]) -> Result<()> {
        let n = i32::try_from(list.len()).map_err(|_| invalid_binary(""))?;
        out.extend_from_slice(&n.to_be_bytes());
        points(out, list);
        Ok(())
    }
    let mut out = Vec::new();
    match value(d)? {
        Geo::Point(p) => points(&mut out, &[*p]),
        Geo::Line { a, b, c } => [a, b, c].into_iter().for_each(|v| float(&mut out, *v)),
        Geo::Lseg(list) => points(&mut out, list),
        Geo::Box(b) => points(&mut out, &[b.high, b.low]),
        Geo::Path { closed, points: list } => {
            out.push(u8::from(*closed));
            counted(&mut out, list)?;
        }
        Geo::Polygon(list) => counted(&mut out, list)?,
        Geo::Circle { center, radius } => {
            points(&mut out, &[*center]);
            float(&mut out, *radius);
        }
    }
    Ok(out)
}
