//! `cube`: boxes and points with up to 100 dimensions.

use super::{arg, array, boolean, comparison, float8, int4, scalar, text, Output};
use crate::datum::Datum;
use crate::scalar::float::{format_float8, parse_float8};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

const MAX_DIMENSIONS: usize = 100;
/// Bit of the binary header that says the two corners are the same and only one follows.
const POINT_BIT: u32 = 0x8000_0000;

/// Two opposite corners, in the order they were given.
#[derive(Clone, Debug, PartialEq)]
pub struct Cube {
    a: Vec<f64>,
    b: Vec<f64>,
}

// PostgreSQL's Min and Max macros, which decide what a NaN does.
fn min(x: f64, y: f64) -> f64 {
    if x < y { x } else { y }
}

fn max(x: f64, y: f64) -> f64 {
    if x > y { x } else { y }
}

fn invalid(detail: String) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for cube").with_detail(detail)
}

fn too_many(message: &str) -> PgError {
    PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, message)
        .with_detail(format!("A cube cannot have more than {MAX_DIMENSIONS} dimensions."))
}

fn element_error(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, message)
}

#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    Number(&'a str),
    Punctuation(&'a str),
    End,
}

struct Scanner<'a> {
    s: &'a str,
    at: usize,
}

impl<'a> Scanner<'a> {
    fn token(&mut self) -> Token<'a> {
        let rest = self.s[self.at..].trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
        self.at = self.s.len() - rest.len();
        let Some(first) = rest.chars().next() else { return Token::End };
        let len = number_len(rest);
        let token = &rest[..if len > 0 { len } else { first.len_utf8() }];
        self.at += token.len();
        if len > 0 { Token::Number(token) } else { Token::Punctuation(token) }
    }
}

/// Length of the number `s` starts with, 0 when it does not start with one.
fn number_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let digits = |from: usize| bytes[from..].iter().take_while(|b| b.is_ascii_digit()).count();
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let word = |at: usize, w: &str| s.get(at..at + w.len()).is_some_and(|t| t.eq_ignore_ascii_case(w));
    if word(sign, "infinity") {
        return sign + 8;
    }
    if word(sign, "inf") {
        return sign + 3;
    }
    if word(0, "nan") {
        return 3;
    }
    let whole = digits(sign);
    let mut end = sign + whole;
    if bytes.get(end) == Some(&b'.') {
        let fraction = digits(end + 1);
        if whole > 0 || fraction > 0 {
            end += 1 + fraction;
        }
    }
    if end == sign {
        return 0;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let exponent_sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits((end + 1 + exponent_sign).min(bytes.len()));
        if exponent > 0 {
            end += 1 + exponent_sign + exponent;
        }
    }
    end
}

fn syntax_error(found: Token) -> PgError {
    invalid(match found {
        Token::End => "syntax error at end of input".to_string(),
        Token::Number(t) | Token::Punctuation(t) => format!("syntax error at or near \"{t}\""),
    })
}

struct Parser<'a> {
    scanner: Scanner<'a>,
    next: Token<'a>,
}

impl<'a> Parser<'a> {
    fn advance(&mut self) -> Token<'a> {
        std::mem::replace(&mut self.next, self.scanner.token())
    }

    fn accept(&mut self, punctuation: &str) -> bool {
        let found = self.next == Token::Punctuation(punctuation);
        if found {
            self.advance();
        }
        found
    }

    fn expect(&mut self, punctuation: &str) -> Result<()> {
        if self.accept(punctuation) { Ok(()) } else { Err(syntax_error(self.next)) }
    }

    /// `number, number, ...`
    fn list(&mut self) -> Result<Vec<&'a str>> {
        let mut out = Vec::new();
        loop {
            match self.next {
                Token::Number(n) => out.push(n),
                other => return Err(syntax_error(other)),
            }
            self.advance();
            if !self.accept(",") {
                return Ok(out);
            }
        }
    }

    /// `(list)` or `()`.
    fn corner(&mut self) -> Result<Vec<&'a str>> {
        self.expect("(")?;
        if self.accept(")") {
            return Ok(Vec::new());
        }
        let list = self.list()?;
        self.expect(")")?;
        Ok(list)
    }

    fn end(&self) -> Result<()> {
        if self.next == Token::End { Ok(()) } else { Err(syntax_error(self.next)) }
    }
}

impl Cube {
    fn point(corner: Vec<f64>) -> Cube {
        Cube { b: corner.clone(), a: corner }
    }

    fn dim(&self) -> usize {
        self.a.len()
    }

    fn is_point(&self) -> bool {
        self.a.iter().zip(&self.b).all(|(x, y)| x == y || (x.is_nan() && y.is_nan()))
    }

    fn low(&self, i: usize) -> f64 {
        min(self.a[i], self.b[i])
    }

    fn high(&self, i: usize) -> f64 {
        max(self.a[i], self.b[i])
    }

    /// The accepted forms are `(1,2),(3,4)`, `[(1,2),(3,4)]`, `(1,2)` and `1,2`.
    pub fn parse(s: &str) -> Result<Cube> {
        let mut scanner = Scanner { s, at: 0 };
        let next = scanner.token();
        let mut p = Parser { scanner, next };
        let (first, second) = if p.accept("[") {
            let first = p.corner()?;
            p.expect(",")?;
            let second = p.corner()?;
            p.expect("]")?;
            (first, Some(second))
        } else if p.next == Token::Punctuation("(") {
            let first = p.corner()?;
            let second = if p.accept(",") { Some(p.corner()?) } else { None };
            (first, second)
        } else {
            (p.list()?, None)
        };
        p.end()?;
        if let Some(second) = second.as_ref().filter(|second| second.len() != first.len()) {
            return Err(invalid(format!("Different point dimensions in ({}) and ({}).", first.join(","), second.join(","))));
        }
        if first.len() > MAX_DIMENSIONS {
            return Err(invalid(format!("A cube cannot have more than {MAX_DIMENSIONS} dimensions.")));
        }
        let numbers = |list: &[&str]| list.iter().map(|n| parse_float8(n)).collect::<Result<Vec<f64>>>();
        let a = numbers(&first)?;
        let b = match second {
            Some(second) => numbers(&second)?,
            None => a.clone(),
        };
        Ok(Cube { a, b })
    }

    pub fn to_text(&self, extra_float_digits: i32) -> Result<String> {
        let corner = |x: &[f64]| -> Result<String> {
            let numbers: Vec<String> = x.iter().map(|v| format_float8(*v, extra_float_digits)).collect::<Result<_>>()?;
            Ok(format!("({})", numbers.join(", ")))
        };
        let first = corner(&self.a)?;
        Ok(if self.is_point() { first } else { format!("{first},{}", corner(&self.b)?) })
    }

    pub fn send(&self) -> Vec<u8> {
        let point = self.is_point();
        let header = self.dim() as u32 | if point { POINT_BIT } else { 0 };
        let mut out = header.to_be_bytes().to_vec();
        for v in self.a.iter().chain(self.b.iter().take(if point { 0 } else { self.dim() })) {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out
    }

    pub fn receive(buf: &[u8]) -> Result<Cube> {
        let short = || PgError::new(SqlState(*b"08P01"), "insufficient data left in message");
        let (header, rest) = buf.split_first_chunk::<4>().ok_or_else(short)?;
        let header = u32::from_be_bytes(*header);
        let dim = (header & !POINT_BIT) as usize;
        if dim > MAX_DIMENSIONS {
            return Err(too_many("cube dimension is too large"));
        }
        let corners = if header & POINT_BIT != 0 { 1 } else { 2 };
        let (values, extra) = rest.as_chunks::<8>();
        if values.len() < dim * corners {
            return Err(short());
        }
        if values.len() > dim * corners || !extra.is_empty() {
            return Err(PgError::new(SqlState(*b"22P03"), "incorrect binary data format"));
        }
        let mut a: Vec<f64> = values.iter().map(|v| f64::from_be_bytes(*v)).collect();
        let b = if corners == 1 { a.clone() } else { a.split_off(dim) };
        Ok(Cube { a, b })
    }

    /// `cube_cmp`: lower corners, then upper corners, over the shared dimensions; the dimensions only
    /// one cube has count as zero in the other, and when even those agree it is the greater one.
    pub fn compare(&self, other: &Cube) -> Ordering {
        if self.dim() < other.dim() {
            return other.compare(self).reverse();
        }
        let shared = other.dim();
        let order = |x: f64, y: f64| match (x > y, x < y) {
            (true, _) => Ordering::Greater,
            (_, true) => Ordering::Less,
            _ => Ordering::Equal,
        };
        let first_difference = |mut orders: Box<dyn Iterator<Item = Ordering> + '_>| orders.find(|o| o.is_ne());
        first_difference(Box::new((0..shared).map(|i| order(self.low(i), other.low(i)))))
            .or_else(|| first_difference(Box::new((0..shared).map(|i| order(self.high(i), other.high(i))))))
            .or_else(|| first_difference(Box::new((shared..self.dim()).map(|i| order(self.low(i), 0.0)))))
            .or_else(|| first_difference(Box::new((shared..self.dim()).map(|i| order(self.high(i), 0.0)))))
            .unwrap_or(self.dim().cmp(&shared))
    }

    /// The same bytes for cubes that [`Self::compare`] finds equal.
    pub fn equality_key(&self) -> Vec<u8> {
        let mut out = vec![self.dim() as u8];
        let sides = (0..self.dim()).map(|i| self.low(i)).chain((0..self.dim()).map(|i| self.high(i)));
        for v in sides {
            // -0 equals 0.
            out.extend_from_slice(&(if v == 0.0 { 0.0f64 } else { v }).to_be_bytes());
        }
        out
    }

    fn contains(&self, other: &Cube) -> bool {
        let shared = self.dim().min(other.dim());
        (shared..other.dim()).all(|i| other.a[i] == 0.0 && other.b[i] == 0.0)
            && (0..shared).all(|i| {
                self.low(i).partial_cmp(&other.low(i)) != Some(Ordering::Greater)
                    && self.high(i).partial_cmp(&other.high(i)) != Some(Ordering::Less)
            })
    }

    fn overlaps(&self, other: &Cube) -> bool {
        let (a, b) = if self.dim() < other.dim() { (other, self) } else { (self, other) };
        (0..b.dim()).all(|i| {
            a.low(i).partial_cmp(&b.high(i)) != Some(Ordering::Greater)
                && a.high(i).partial_cmp(&b.low(i)) != Some(Ordering::Less)
        }) && (b.dim()..a.dim()).all(|i| {
            a.low(i).partial_cmp(&0.0) != Some(Ordering::Greater)
                && a.high(i).partial_cmp(&0.0) != Some(Ordering::Less)
        })
    }

    /// Combine the lower and upper bounds of each dimension; a missing dimension is zero.
    fn combine(&self, other: &Cube, low: fn(f64, f64) -> f64, high: fn(f64, f64) -> f64) -> Cube {
        let (a, b) = if self.dim() < other.dim() { (other, self) } else { (self, other) };
        let bound = |i: usize, of_b: fn(&Cube, usize) -> f64| if i < b.dim() { of_b(b, i) } else { 0.0 };
        Cube {
            a: (0..a.dim()).map(|i| low(bound(i, Cube::low), a.low(i))).collect(),
            b: (0..a.dim()).map(|i| high(bound(i, Cube::high), a.high(i))).collect(),
        }
    }

    /// The gap between the cubes in each dimension.
    fn gaps(&self, other: &Cube) -> Vec<f64> {
        let (a, b) = if self.dim() < other.dim() { (other, self) } else { (self, other) };
        let gap = |i: usize| {
            let (low, high) = if i < b.dim() { (b.low(i), b.high(i)) } else { (0.0, 0.0) };
            if a.high(i) <= low {
                low - a.high(i)
            } else if a.low(i) > high {
                a.low(i) - high
            } else {
                0.0
            }
        };
        (0..a.dim()).map(gap).collect()
    }

    fn enlarge(&self, by: f64, dimensions: i32) -> Cube {
        let wanted = usize::try_from(dimensions).unwrap_or(0).min(MAX_DIMENSIONS);
        let dim = if by > 0.0 { self.dim().max(wanted) } else { self.dim() };
        let mut out = Cube { a: Vec::with_capacity(dim), b: Vec::with_capacity(dim) };
        for i in 0..self.dim() {
            let (mut low, mut high) = if self.a[i] >= self.b[i] {
                (self.b[i] - by, self.a[i] + by)
            } else {
                (self.a[i] - by, self.b[i] + by)
            };
            if low > high {
                low = low.midpoint(high);
                high = low;
            }
            out.a.push(low);
            out.b.push(high);
        }
        out.a.resize(dim, -by);
        out.b.resize(dim, by);
        out
    }

    fn with_dimension(mut self, low: f64, high: f64) -> Result<Cube> {
        if self.dim() + 1 > MAX_DIMENSIONS {
            return Err(too_many("can't extend cube"));
        }
        self.a.push(low);
        self.b.push(high);
        Ok(self)
    }
}

fn cube(args: &[Datum], i: usize) -> Result<Cube> {
    Cube::parse(text(args, i)?)
}

fn made(c: Cube) -> Result<Option<Output>> {
    scalar(Datum::Text(c.to_text(1)?))
}

/// The coordinates of a `float8[]` argument.
fn corner(args: &[Datum], i: usize, too_long: &str) -> Result<Vec<f64>> {
    let items = &array(args, i)?.items;
    if items.iter().any(Datum::is_null) {
        return Err(element_error("cannot work with arrays containing NULLs"));
    }
    if items.len() > MAX_DIMENSIONS {
        return Err(too_many(too_long));
    }
    (0..items.len()).map(|k| float8(items, k)).collect()
}

/// The dimensions a subset takes, from 0.
fn chosen(args: &[Datum], c: &Cube) -> Result<Vec<usize>> {
    let items = &array(args, 1)?.items;
    if items.iter().any(Datum::is_null) {
        return Err(element_error("cannot work with arrays containing NULLs"));
    }
    if items.len() > MAX_DIMENSIONS {
        return Err(too_many("array is too long"));
    }
    (0..items.len())
        .map(|k| match usize::try_from(int4(items, k)?) {
            Ok(n) if n >= 1 && n <= c.dim() => Ok(n - 1),
            _ => Err(element_error("Index out of bounds")),
        })
        .collect()
}

pub(super) fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let number = |v: f64| scalar(Datum::Float8(v));
    match symbol {
        "cube_a_f8" => made(Cube::point(corner(args, 0, "array is too long")?)),
        "cube_a_f8_f8" => {
            let a = array(args, 0)?;
            let b = array(args, 1)?;
            if a.items.iter().chain(&b.items).any(Datum::is_null) {
                return Err(element_error("cannot work with arrays containing NULLs"));
            }
            let first = corner(args, 0, "can't extend cube")?;
            if b.items.len() != first.len() {
                return Err(element_error("UR and LL arrays must be of same length"));
            }
            made(Cube { a: first, b: corner(args, 1, "can't extend cube")? })
        }
        "cube_f8" => made(Cube::point(vec![float8(args, 0)?])),
        "cube_f8_f8" => made(Cube { a: vec![float8(args, 0)?], b: vec![float8(args, 1)?] }),
        "cube_c_f8" => {
            let x = float8(args, 1)?;
            made(cube(args, 0)?.with_dimension(x, x)?)
        }
        "cube_c_f8_f8" => made(cube(args, 0)?.with_dimension(float8(args, 1)?, float8(args, 2)?)?),
        "cube_contains" => boolean(cube(args, 0)?.contains(&cube(args, 1)?)),
        "cube_contained" => boolean(cube(args, 1)?.contains(&cube(args, 0)?)),
        "cube_overlap" => boolean(cube(args, 0)?.overlaps(&cube(args, 1)?)),
        "cube_union" => made(cube(args, 0)?.combine(&cube(args, 1)?, min, max)),
        "cube_inter" => made(cube(args, 0)?.combine(&cube(args, 1)?, max, min)),
        "cube_size" => {
            let c = cube(args, 0)?;
            if c.is_point() {
                return number(0.0);
            }
            number(c.a.iter().zip(&c.b).fold(1.0, |size, (a, b)| size * (a - b).abs()))
        }
        "cube_subset" => {
            let c = cube(args, 0)?;
            let chosen = chosen(args, &c)?;
            made(Cube { a: chosen.iter().map(|&i| c.a[i]).collect(), b: chosen.iter().map(|&i| c.b[i]).collect() })
        }
        "cube_distance" => number(cube(args, 0)?.gaps(&cube(args, 1)?).iter().map(|d| d * d).sum::<f64>().sqrt()),
        "distance_taxicab" => number(cube(args, 0)?.gaps(&cube(args, 1)?).iter().map(|d| d.abs()).sum()),
        "distance_chebyshev" => {
            let gaps = cube(args, 0)?.gaps(&cube(args, 1)?);
            number(gaps.iter().fold(0.0, |far, d| if d.abs() > far { d.abs() } else { far }))
        }
        "cube_is_point" => boolean(cube(args, 0)?.is_point()),
        "cube_dim" => scalar(Datum::Int4(cube(args, 0)?.dim() as i32)),
        "cube_enlarge" => made(cube(args, 0)?.enlarge(float8(args, 1)?, int4(args, 2)?)),
        "cube_ll_coord" | "cube_ur_coord" => {
            let c = cube(args, 0)?;
            let i = usize::try_from(int4(args, 1)?).ok().and_then(|n| n.checked_sub(1)).filter(|i| *i < c.dim());
            number(i.map_or(0.0, |i| if symbol == "cube_ll_coord" { c.low(i) } else { c.high(i) }))
        }
        "cube_coord" => {
            let (c, n) = (cube(args, 0)?, int4(args, 1)?);
            let at = usize::try_from(n).ok().and_then(|n| n.checked_sub(1)).filter(|i| *i < 2 * c.dim());
            let at = at.ok_or_else(|| element_error(format!("cube index {n} is out of bounds")))?;
            number(if at < c.dim() { c.a[at] } else { c.b[at - c.dim()] })
        }
        "cube_coord_llur" => {
            let (c, n) = (cube(args, 0)?, int4(args, 1)?);
            if n == 0 {
                return Err(element_error("zero cube index is not defined"));
            }
            // Odd numbers are lower bounds, even ones upper bounds; a negative number negates.
            let at = n.unsigned_abs() as usize - 1;
            let value = match at / 2 {
                i if i >= c.dim() => 0.0,
                i if at % 2 == 1 => c.high(i),
                i => c.low(i),
            };
            number(if n < 0 { -value } else { value })
        }
        _ => {
            let Some(suffix) = symbol.strip_prefix("cube_").filter(|_| args.len() == 2) else { return Ok(None) };
            if !matches!(suffix, "eq" | "ne" | "lt" | "le" | "gt" | "ge" | "cmp") || arg(args, 0)?.as_str().is_none() {
                return Ok(None);
            }
            Ok(comparison(suffix, cube(args, 0)?.compare(&cube(args, 1)?)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(s: &str) -> String {
        Cube::parse(s).and_then(|c| c.to_text(1)).expect("parses")
    }

    fn detail_of(s: &str) -> String {
        Cube::parse(s).expect_err("is refused").into_inner().detail.unwrap_or_default()
    }

    #[test]
    fn input_forms_and_canonical_text() {
        assert_eq!(text_of("1,2"), "(1, 2)");
        assert_eq!(text_of("[(1),(2)]"), "(1),(2)");
        assert_eq!(text_of("(1,2),(1,2)"), "(1, 2)");
        assert_eq!(text_of("()"), "()");
        assert_eq!(text_of(" ( 1e3 , -.5 ) "), "(1000, -0.5)");
        assert_eq!(text_of("inf,nan,-Infinity"), "(Infinity, NaN, -Infinity)");
    }

    #[test]
    fn syntax_errors() {
        assert_eq!(detail_of("(1,2),(3)"), "Different point dimensions in (1,2) and (3).");
        assert_eq!(detail_of("(1,2"), "syntax error at end of input");
        assert_eq!(detail_of("(1),(2),(3)"), "syntax error at or near \",\"");
        assert_eq!(detail_of("1..2"), "syntax error at or near \".2\"");
        assert_eq!(detail_of("[1,2]"), "syntax error at or near \"1\"");
    }

    #[test]
    fn missing_dimensions_count_as_zero() {
        let cmp = |a: &str, b: &str| Cube::parse(a).unwrap().compare(&Cube::parse(b).unwrap());
        assert_eq!(cmp("(1)", "(1,0)"), Ordering::Less);
        assert_eq!(cmp("(1)", "(1,-1)"), Ordering::Greater);
        assert_eq!(cmp("1", "(1),(1)"), Ordering::Equal);
        assert!(Cube::parse("(1)").unwrap().contains(&Cube::parse("(1,0)").unwrap()));
    }

    #[test]
    fn enlarging_past_nothing_keeps_the_middle() {
        let c = Cube::parse("(1,2),(3,4)").unwrap();
        assert_eq!(c.enlarge(-5.0, 3).to_text(1).unwrap(), "(2, 3)");
        assert_eq!(c.enlarge(1.0, 3).to_text(1).unwrap(), "(0, 1, -1),(4, 5, 1)");
    }

    #[test]
    fn binary_round_trip() {
        for s in ["(1, 2),(3, 4)", "(1, 2)", "()"] {
            let c = Cube::parse(s).unwrap();
            assert_eq!(Cube::receive(&c.send()).unwrap(), c);
        }
    }
}
