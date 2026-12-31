//! `seg`: line segments or floating-point intervals that remember how precisely their ends were
//! written (`seg.c`, `segparse.y`, `segscan.l`). The stored text holds the two ends exactly, with their
//! significant digits and their markers.

use std::cmp::Ordering;

use pgarbor_common::{PgError, Result, SqlState};

use super::{scalar, text, Output};
use crate::datum::Datum;

const FLT_DIG: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seg {
    lower: f32,
    upper: f32,
    lower_digits: u8,
    upper_digits: u8,
    /// `<`, `>`, `~`, `-` (no end) or 0.
    lower_mark: u8,
    upper_mark: u8,
}

#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    Range(&'a str),
    PlusMinus(&'a str),
    Number(&'a str),
    Mark(&'a str),
    Other(&'a str),
    End,
}

/// The next token of the scanner, and what follows it.
fn token(input: &str) -> (Token<'_>, &str) {
    let input = input.trim_start_matches([' ', '\t', '\n', '\r', '\x0c', '\x0b']);
    let bytes = input.as_bytes();
    let digits = |from: usize| bytes.iter().skip(from).take_while(|b| b.is_ascii_digit()).count();
    let split = |n: usize| input.split_at(n);
    if input.is_empty() {
        return (Token::End, input);
    }
    if input.starts_with("..") {
        let (t, rest) = split(if input.starts_with("...") { 3 } else { 2 });
        return (Token::Range(t), rest);
    }
    for sign in ["'+-'", "(+-)"] {
        if input.starts_with(sign) {
            let (t, rest) = split(sign.len());
            return (Token::PlusMinus(t), rest);
        }
    }
    if matches!(bytes[0], b'<' | b'>' | b'~') {
        let (t, rest) = split(1);
        return (Token::Mark(t), rest);
    }
    let sign = usize::from(matches!(bytes[0], b'+' | b'-'));
    let whole = digits(sign);
    let mut end = sign + whole;
    let has_number = if whole > 0 {
        if bytes.get(end) == Some(&b'.') {
            let frac = digits(end + 1);
            // Leave `..` / `...` range operators intact after an integer (e.g. `1..2`).
            if frac > 0 || bytes.get(end + 1) != Some(&b'.') {
                end += 1 + frac;
            }
        }
        true
    } else if bytes.get(end) == Some(&b'.') && digits(end + 1) > 0 {
        end += 1 + digits(end + 1);
        true
    } else {
        false
    };
    if has_number {
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let exp_sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let exponent = digits(end + 1 + exp_sign);
            if exponent > 0 {
                end += 1 + exp_sign + exponent;
            }
        }
        let (t, rest) = split(end);
        return (Token::Number(t), rest);
    }
    let (t, rest) = split(input.chars().next().map_or(0, char::len_utf8));
    (Token::Other(t), rest)
}

fn syntax_error(found: Token<'_>) -> PgError {
    let detail = match found {
        Token::End => "syntax error at end of input".to_string(),
        Token::Range(t) | Token::PlusMinus(t) | Token::Number(t) | Token::Mark(t) | Token::Other(t) => {
            format!("syntax error at or near \"{t}\"")
        }
    };
    PgError::new(SqlState::SYNTAX_ERROR, "bad seg representation").with_detail(detail)
}

/// `float4in`.
fn number(text: &str) -> Result<f32> {
    let value: f32 = text.parse().map_err(|_| syntax_error(Token::Number(text)))?;
    let mantissa = text.split(['e', 'E']).next().unwrap_or_default();
    if value.is_infinite() || (value == 0.0 && mantissa.bytes().any(|b| matches!(b, b'1'..=b'9'))) {
        return Err(PgError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("\"{text}\" is out of range for type real"),
        ));
    }
    Ok(value)
}

/// `significant_digits`, clamped.
fn digits_of(text: &str) -> u8 {
    let mut rest = text.trim_start_matches(['0', '+', '-']).as_bytes();
    let mut zeroes = 1usize;
    while let Some((&c @ (b'0' | b'.'), tail)) = rest.split_first() {
        zeroes += usize::from(c != b'.');
        rest = tail;
    }
    let n = rest.iter().take_while(|c| c.is_ascii_digit() || **c == b'.').filter(|c| **c != b'.').count();
    let n = if n == 0 { zeroes } else { n };
    n.min(usize::from(FLT_DIG)) as u8
}

/// The digits and the decimal exponent of `value` written with `digits` significant digits.
fn scientific(value: f32, digits: usize) -> (String, i32) {
    let written = format!("{:.*e}", digits - 1, f64::from(value));
    match written.split_once('e') {
        Some((mantissa, exponent)) => (mantissa.to_string(), exponent.parse().unwrap_or(0)),
        None => (written, 0),
    }
}

fn exponential(mantissa: &str, exponent: i32) -> String {
    format!("{mantissa}e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.unsigned_abs())
}

fn not_finite(value: f32) -> Option<&'static str> {
    if value.is_finite() {
        None
    } else if value.is_nan() {
        Some("nan")
    } else if value > 0.0 {
        Some("inf")
    } else {
        Some("-inf")
    }
}

/// C's `%g`.
fn general(value: f32) -> String {
    if let Some(word) = not_finite(value) {
        return word.to_string();
    }
    let strip = |s: &str| {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s.to_string()
        }
    };
    let (mantissa, exponent) = scientific(value, 6);
    if !(-4..6).contains(&exponent) {
        exponential(&strip(&mantissa), exponent)
    } else {
        strip(&format!("{:.*}", (5 - exponent) as usize, f64::from(value)))
    }
}

/// `restore`: `value` with `digits` significant digits, in plain notation when its exponent is small.
fn restore(value: f32, digits: u8) -> String {
    if let Some(word) = not_finite(value) {
        return word.to_string();
    }
    let n = usize::from(if digits == 0 { FLT_DIG } else { digits.min(FLT_DIG) });
    let (mantissa, exponent) = scientific(value, n);
    if exponent == 0 {
        return mantissa;
    }
    if exponent.unsigned_abs() > 4 {
        return exponential(&mantissa, exponent);
    }
    let sign = if mantissa.starts_with('-') { "-" } else { "" };
    let mut figures: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if exponent < 0 {
        let zeroes = "0".repeat(exponent.unsigned_abs() as usize - 1);
        return format!("{sign}0.{zeroes}{figures}");
    }
    let whole = exponent as usize + 1;
    if whole >= n {
        // No digit would follow the point: stays in exponent notation, written the short way.
        return format!("{mantissa}e{exponent}");
    }
    figures.insert(whole, '.');
    format!("{sign}{figures}")
}

impl Seg {
    pub fn parse(input: &str) -> Result<Seg> {
        let mut rest = input;
        let mut next = || {
            let (t, tail) = token(rest);
            rest = tail;
            t
        };
        // A boundary: an optional marker and a number.
        struct End {
            value: f32,
            digits: u8,
            mark: u8,
        }
        let first = next();
        fn boundary<'a>(first: Token<'a>, next: &mut dyn FnMut() -> Token<'a>) -> Result<End> {
            let (mark, found) = match first {
                Token::Mark(m) => (m.as_bytes()[0], next()),
                found => (0, found),
            };
            let Token::Number(text) = found else { return Err(syntax_error(found)) };
            Ok(End { value: number(text)?, digits: digits_of(text), mark })
        }
        let open = |value: f32| End { value, digits: 0, mark: b'-' };
        let both = |lower: &End, upper: &End| Seg {
            lower: lower.value,
            upper: upper.value,
            lower_digits: lower.digits,
            upper_digits: upper.digits,
            lower_mark: lower.mark,
            upper_mark: upper.mark,
        };
        let finish = |found: Token<'_>| match found {
            Token::End => Ok(()),
            found => Err(syntax_error(found)),
        };
        if matches!(first, Token::Range(_)) {
            let token = next();
            let upper = boundary(token, &mut next)?;
            finish(next())?;
            return Ok(both(&open(f32::NEG_INFINITY), &upper));
        }
        let lower = boundary(first, &mut next)?;
        match next() {
            Token::End => Ok(both(&lower, &lower)),
            Token::Range(_) => match next() {
                Token::End => Ok(both(&lower, &open(f32::INFINITY))),
                token => {
                    let upper = boundary(token, &mut next)?;
                    finish(next())?;
                    if lower.value > upper.value {
                        return Err(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            format!(
                                "swapped boundaries: {} is greater than {}",
                                general(lower.value),
                                general(upper.value)
                            ),
                        ));
                    }
                    Ok(both(&lower, &upper))
                }
            },
            // The deviation is a plain number; the middle's marker is dropped.
            Token::PlusMinus(_) => {
                let found = next();
                let Token::Number(text) = found else { return Err(syntax_error(found)) };
                let (deviation, precision) = (number(text)?, digits_of(text));
                finish(next())?;
                let (low, high) = (lower.value - deviation, lower.value + deviation);
                let digits = |end: f32| digits_of(&general(end)).max(lower.digits.max(precision));
                Ok(Seg {
                    lower: low,
                    upper: high,
                    lower_digits: digits(low),
                    upper_digits: digits(high),
                    lower_mark: 0,
                    upper_mark: 0,
                })
            }
            found => Err(syntax_error(found)),
        }
    }

    /// What `seg_out` prints.
    pub fn show(&self) -> String {
        let marked = |m: u8| if matches!(m, b'>' | b'<' | b'~') { char::from(m).to_string() } else { String::new() };
        let mut out = marked(self.lower_mark);
        if self.lower == self.upper && self.lower_mark == self.upper_mark {
            out.push_str(&restore(self.lower, self.lower_digits));
            return out;
        }
        if self.lower_mark != b'-' {
            out.push_str(&restore(self.lower, self.lower_digits));
            out.push(' ');
        }
        out.push_str("..");
        if self.upper_mark != b'-' {
            out.push(' ');
            out.push_str(&marked(self.upper_mark));
            out.push_str(&restore(self.upper, self.upper_digits));
        }
        out
    }

    pub fn encode(&self) -> String {
        format!(
            "{:08x}{:08x}{}{}{:02x}{:02x}",
            self.lower.to_bits(),
            self.upper.to_bits(),
            self.lower_digits,
            self.upper_digits,
            self.lower_mark,
            self.upper_mark
        )
    }

    pub fn decode(stored: &str) -> Result<Seg> {
        let field = |from: usize, to: usize, radix: u32| {
            stored.get(from..to).and_then(|s| u32::from_str_radix(s, radix).ok()).ok_or_else(|| PgError::internal("bad stored seg"))
        };
        Ok(Seg {
            lower: f32::from_bits(field(0, 8, 16)?),
            upper: f32::from_bits(field(8, 16, 16)?),
            lower_digits: field(16, 17, 10)? as u8,
            upper_digits: field(17, 18, 10)? as u8,
            lower_mark: field(18, 20, 16)? as u8,
            upper_mark: field(20, 22, 16)? as u8,
        })
    }

    /// `seg_cmp`.
    pub fn compare(&self, b: &Seg) -> Ordering {
        let a = self;
        // Where a marker puts an end among equal values: `-` (none), `<`, plain, `>`.
        let rank = |mark: u8, open: i8| match mark {
            b'-' => 2 * open,
            b'<' => -1,
            b'>' => 1,
            _ => 0,
        };
        let number = |x: f32, y: f32| x.partial_cmp(&y).unwrap_or(Ordering::Equal);
        let end = |x: u8, y: u8, open: i8| if x == y { Ordering::Equal } else { rank(x, open).cmp(&rank(y, open)) };
        number(a.lower, b.lower)
            .then_with(|| end(a.lower_mark, b.lower_mark, -1))
            // An end with fewer digits is blurrier: it starts earlier and stops later.
            .then_with(|| a.lower_digits.cmp(&b.lower_digits))
            .then_with(|| (b.lower_mark == b'~').cmp(&(a.lower_mark == b'~')))
            .then_with(|| number(a.upper, b.upper))
            .then_with(|| end(a.upper_mark, b.upper_mark, 1))
            .then_with(|| b.upper_digits.cmp(&a.upper_digits))
            .then_with(|| (a.upper_mark == b'~').cmp(&(b.upper_mark == b'~')))
    }

    /// The hull of two segments, or their intersection, each end keeping its digits and marker.
    fn combine(a: &Seg, b: &Seg, union: bool) -> Seg {
        let upper = if (a.upper > b.upper) == union && a.upper != b.upper { a } else { b };
        let lower = if (a.lower < b.lower) == union && a.lower != b.lower { a } else { b };
        Seg {
            lower: lower.lower,
            lower_digits: lower.lower_digits,
            lower_mark: lower.lower_mark,
            upper: upper.upper,
            upper_digits: upper.upper_digits,
            upper_mark: upper.upper_mark,
        }
    }
}

pub fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    if !symbol.starts_with("seg_") {
        return Ok(None);
    }
    let at = |i: usize| Seg::decode(text(args, i)?);
    let boolean = |v: bool| scalar(Datum::Bool(v));
    let value = |s: Seg| scalar(Datum::Text(s.encode()));
    match symbol {
        "seg_size" => scalar(Datum::Float4((at(0)?.upper - at(0)?.lower).abs())),
        "seg_center" => scalar(Datum::Float4((f64::from(at(0)?.lower + at(0)?.upper) / 2.0) as f32)),
        "seg_lower" => scalar(Datum::Float4(at(0)?.lower)),
        "seg_upper" => scalar(Datum::Float4(at(0)?.upper)),
        _ => {
            let (a, b) = (at(0)?, at(1)?);
            let contains = |a: &Seg, b: &Seg| a.lower <= b.lower && a.upper >= b.upper;
            match symbol {
                "seg_contains" => boolean(contains(&a, &b)),
                "seg_contained" => boolean(contains(&b, &a)),
                "seg_overlap" => {
                    let contains_point = |x: &Seg, pt: f32| x.upper >= pt && x.lower <= pt;
                    boolean(contains_point(&a, b.upper) || contains_point(&b, a.upper))
                }
                "seg_over_left" => boolean(a.upper <= b.upper),
                "seg_over_right" => boolean(a.lower >= b.lower),
                "seg_left" => boolean(a.upper < b.lower),
                "seg_right" => boolean(a.lower > b.upper),
                "seg_same" => boolean(a.compare(&b).is_eq()),
                "seg_different" => boolean(a.compare(&b).is_ne()),
                "seg_lt" => boolean(a.compare(&b).is_lt()),
                "seg_le" => boolean(a.compare(&b).is_le()),
                "seg_gt" => boolean(a.compare(&b).is_gt()),
                "seg_ge" => boolean(a.compare(&b).is_ge()),
                "seg_cmp" => scalar(Datum::Int4(a.compare(&b) as i32)),
                "seg_union" => value(Seg::combine(&a, &b, true)),
                "seg_inter" => value(Seg::combine(&a, &b, false)),
                _ => Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_leading_and_trailing_decimal_points() {
        let s = Seg::parse(".5").unwrap();
        assert_eq!((s.lower, s.upper), (0.5, 0.5));
        let neg = Seg::parse("-.5").unwrap();
        assert_eq!((neg.lower, neg.upper), (-0.5, -0.5));
        let trail = Seg::parse("1.").unwrap();
        assert_eq!((trail.lower, trail.upper), (1.0, 1.0));
        let range = Seg::parse(".5..1.5").unwrap();
        assert_eq!((range.lower, range.upper), (0.5, 1.5));
        let int_range = Seg::parse("1..2").unwrap();
        assert_eq!((int_range.lower, int_range.upper), (1.0, 2.0));
        let spaced = Seg::parse("1. .. 2.").unwrap();
        assert_eq!((spaced.lower, spaced.upper), (1.0, 2.0));
        let exp = Seg::parse("1.e2").unwrap();
        assert_eq!((exp.lower, exp.upper), (100.0, 100.0));
        let open_hi = Seg::parse("..5").unwrap();
        assert_eq!((open_hi.lower, open_hi.upper), (f32::NEG_INFINITY, 5.0));
    }
}
