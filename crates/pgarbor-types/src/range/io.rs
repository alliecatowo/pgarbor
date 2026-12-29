//! Text and binary I/O of ranges and multiranges.
//!
//! Text: `[lower,upper)`, `(,)`, `empty`; multirange `{r1,r2}`. A bound is quoted when it is an empty
//! string or contains whitespace or one of `"\()[],`; inside quotes `"` and `\` are doubled.
//!
//! Binary range: one flag byte, then each present bound as `int4 length` + the subtype's binary form.
//! Binary multirange: `int4 count`, then each range as `int4 length` + the binary range.
use super::{make_multirange, make_range, multirange_arg, range_arg, range_info, range_of_multirange, Multirange, Range, RangeBound};
use crate::context::IoCtx;
use crate::datum::{Datum, TypeId};
use crate::io as tio;
use pgarbor_common::{PgError, Result, SqlState};

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn skip_spaces(b: &[u8], mut pos: usize) -> usize {
    while b.get(pos).is_some_and(|c| is_space(*c)) {
        pos += 1;
    }
    pos
}

fn malformed(kind: &str, literal: &str, detail: &str) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("malformed {kind} literal: \"{literal}\""))
        .with_detail(detail)
}

/// Bound text and inclusivity as written; `None` text = unbounded.
struct ParsedRange {
    lower: Option<String>,
    lower_inclusive: bool,
    upper: Option<String>,
    upper_inclusive: bool,
}

struct RangeParser<'a> {
    literal: &'a str,
    pos: usize,
}

impl RangeParser<'_> {
    fn error(&self, detail: &str) -> PgError {
        malformed("range", self.literal, detail)
    }

    fn peek(&self) -> Option<u8> {
        self.literal.as_bytes().get(self.pos).copied()
    }

    fn skip_spaces(&mut self) {
        self.pos = skip_spaces(self.literal.as_bytes(), self.pos);
    }

    /// `None` for the empty range.
    fn parse(mut self) -> Result<Option<ParsedRange>> {
        self.skip_spaces();
        let rest = &self.literal.as_bytes()[self.pos..];
        if rest.get(..5).is_some_and(|w| w.eq_ignore_ascii_case(b"empty")) {
            self.pos += 5;
            self.skip_spaces();
            return match self.peek() {
                None => Ok(None),
                Some(_) => Err(self.error("Junk after \"empty\" key word.")),
            };
        }
        let lower_inclusive = match self.peek() {
            Some(b'[') => true,
            Some(b'(') => false,
            _ => return Err(self.error("Missing left parenthesis or bracket.")),
        };
        self.pos += 1;
        let lower = self.bound()?;
        if self.peek() != Some(b',') {
            return Err(self.error("Missing comma after lower bound."));
        }
        self.pos += 1;
        let upper = self.bound()?;
        let upper_inclusive = match self.peek() {
            Some(b']') => true,
            Some(b')') => false,
            // `bound` stops only at a delimiter, so the remaining one is a comma.
            _ => return Err(self.error("Too many commas.")),
        };
        self.pos += 1;
        self.skip_spaces();
        if self.peek().is_some() {
            return Err(self.error("Junk after right parenthesis or bracket."));
        }
        Ok(Some(ParsedRange { lower, lower_inclusive, upper, upper_inclusive }))
    }

    /// Reads up to an unquoted `,` `)` `]` (an opening parenthesis or bracket is part of the bound), removing quotes and escapes. A bound with no
    /// characters at all (not even quotes) is unbounded.
    fn bound(&mut self) -> Result<Option<String>> {
        if matches!(self.peek(), Some(b',' | b')' | b']')) {
            return Ok(None);
        }
        let mut text = String::new();
        let mut quoted = false;
        loop {
            let Some(c) = self.literal[self.pos..].chars().next() else {
                return Err(self.error("Unexpected end of input."));
            };
            if !quoted && matches!(c, ',' | ')' | ']') {
                return Ok(Some(text));
            }
            self.pos += c.len_utf8();
            match c {
                '\\' => {
                    let Some(next) = self.literal[self.pos..].chars().next() else {
                        return Err(self.error("Unexpected end of input."));
                    };
                    self.pos += next.len_utf8();
                    text.push(next);
                }
                '"' if !quoted => quoted = true,
                '"' if self.peek() == Some(b'"') => {
                    self.pos += 1;
                    text.push('"');
                }
                '"' => quoted = false,
                _ => text.push(c),
            }
        }
    }
}

/// `range_in`
pub(crate) fn range_input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    let subtype = TypeId::new(range_info(ctx.env, ty.oid)?.subtype, ty.typmod);
    let Some(parsed) = (RangeParser { literal: s, pos: 0 }).parse()? else {
        return Ok(Datum::Range(Box::new(Range::empty(ty.oid))));
    };
    let bound = |text: Option<String>, inclusive| match text {
        Some(t) => Ok(RangeBound { value: Some(tio::input(ctx, subtype, &t)?), inclusive }),
        None => Ok::<_, PgError>(RangeBound::INFINITE),
    };
    let lower = bound(parsed.lower, parsed.lower_inclusive)?;
    let upper = bound(parsed.upper, parsed.upper_inclusive)?;
    Ok(Datum::Range(Box::new(make_range(ctx.env, ty.oid, lower, upper)?)))
}

fn push_bound(out: &mut String, text: &str) {
    let special = |b: u8| matches!(b, b'"' | b'\\' | b'(' | b')' | b'[' | b']' | b',') || is_space(b);
    if !text.is_empty() && !text.bytes().any(special) {
        out.push_str(text);
        return;
    }
    out.push('"');
    for c in text.chars() {
        if matches!(c, '"' | '\\') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('"');
}

fn range_text(ctx: &IoCtx, r: &Range) -> Result<String> {
    let Some((lower, upper)) = &r.bounds else { return Ok("empty".to_string()) };
    let subtype = TypeId::of(range_info(ctx.env, r.type_oid)?.subtype);
    let mut out = String::from(if lower.inclusive { "[" } else { "(" });
    if let Some(v) = &lower.value {
        push_bound(&mut out, &tio::output(ctx, subtype, v)?);
    }
    out.push(',');
    if let Some(v) = &upper.value {
        push_bound(&mut out, &tio::output(ctx, subtype, v)?);
    }
    out.push(if upper.inclusive { ']' } else { ')' });
    Ok(out)
}

/// `range_out`
pub(crate) fn range_output(ctx: &IoCtx, d: &Datum) -> Result<String> {
    range_text(ctx, range_arg(d)?)
}

struct Message<'a>(&'a [u8]);

impl<'a> Message<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn int4(&mut self) -> Result<i32> {
        let mut b = [0u8; 4];
        b.copy_from_slice(self.take(4)?);
        Ok(i32::from_be_bytes(b))
    }

    /// A length-prefixed field.
    fn field(&mut self) -> Result<&'a [u8]> {
        let len = self.int4()?;
        let len = usize::try_from(len)
            .map_err(|_| PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"))?;
        self.take(len)
    }

    fn finish(&self) -> Result<()> {
        if self.0.is_empty() { Ok(()) } else { Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "invalid message format")) }
    }
}

/// `range_recv`
pub(crate) fn range_recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let subtype = TypeId::new(range_info(ctx.env, ty.oid)?.subtype, ty.typmod);
    let mut msg = Message(buf);
    // PostgreSQL ignores flag bits it does not know.
    let Ok(&[flags]) = msg.take(1) else {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "no data left in message"));
    };
    let range = Range::from_flags(ty.oid, flags, || tio::recv_leading(ctx, subtype, msg.field()?))?;
    msg.finish()?;
    let range = match range.bounds {
        None => Range::empty(ty.oid),
        Some((lower, upper)) => make_range(ctx.env, ty.oid, lower, upper)?,
    };
    Ok(Datum::Range(Box::new(range)))
}

fn put_field(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let len = i32::try_from(bytes.len())
        .map_err(|_| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "range bound is too large to send"))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn range_bytes(ctx: &IoCtx, r: &Range) -> Result<Vec<u8>> {
    let subtype = TypeId::of(range_info(ctx.env, r.type_oid)?.subtype);
    let mut out = vec![r.flags()];
    for v in r.values() {
        put_field(&mut out, &tio::send(ctx, subtype, v)?)?;
    }
    Ok(out)
}

/// `range_send`
pub(crate) fn range_send(ctx: &IoCtx, d: &Datum) -> Result<Vec<u8>> {
    range_bytes(ctx, range_arg(d)?)
}

/// End of the range literal that starts at `start` with `[` or `(`: one past its closing bracket.
fn range_literal_end(b: &[u8], start: usize) -> Option<usize> {
    let mut quoted = false;
    let mut pos = start + 1;
    while let Some(c) = b.get(pos) {
        pos += 1;
        match c {
            b'\\' => pos += 1,
            b'"' => quoted = !quoted,
            b')' | b']' if !quoted => return Some(pos),
            _ => {}
        }
    }
    None
}

/// `multirange_in`
pub(crate) fn multirange_input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    let error = |detail: &str| malformed("multirange", s, detail);
    let range_ty = TypeId::new(range_of_multirange(ctx.env, ty.oid)?, ty.typmod);
    let b = s.as_bytes();
    let mut pos = skip_spaces(b, 0);
    if b.get(pos) != Some(&b'{') {
        return Err(error("Missing left brace."));
    }
    pos = skip_spaces(b, pos + 1);
    let mut ranges = Vec::new();
    let mut first = true;
    loop {
        match b.get(pos) {
            None => return Err(error("Unexpected end of input.")),
            Some(b'}') if first => break,
            Some(b'[' | b'(') => {
                let end = range_literal_end(b, pos).ok_or_else(|| error("Unexpected end of input."))?;
                match range_input(ctx, range_ty, &s[pos..end])? {
                    Datum::Range(r) => ranges.push(*r),
                    other => return Err(crate::datum::type_mismatch("range", &other)),
                }
                pos = end;
            }
            Some(_) if b[pos..].get(..5).is_some_and(|w| w.eq_ignore_ascii_case(b"empty")) => pos += 5,
            Some(_) => return Err(error("Expected range start.")),
        }
        first = false;
        pos = skip_spaces(b, pos);
        match b.get(pos) {
            None => return Err(error("Unexpected end of input.")),
            Some(b',') => pos = skip_spaces(b, pos + 1),
            Some(b'}') => break,
            Some(_) => return Err(error("Expected comma or end of multirange.")),
        }
    }
    if skip_spaces(b, pos + 1) != b.len() {
        return Err(error("Junk after closing right brace."));
    }
    Ok(Datum::Multirange(Box::new(make_multirange(ctx.env, ty.oid, ranges)?)))
}

/// `multirange_out`
pub(crate) fn multirange_output(ctx: &IoCtx, d: &Datum) -> Result<String> {
    let texts = multirange_arg(d)?.ranges.iter().map(|r| range_text(ctx, r)).collect::<Result<Vec<_>>>()?;
    Ok(format!("{{{}}}", texts.join(",")))
}

/// `multirange_recv`
pub(crate) fn multirange_recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let range_ty = TypeId::new(range_of_multirange(ctx.env, ty.oid)?, ty.typmod);
    let mut msg = Message(buf);
    let count = msg.int4()?;
    if count < 0 {
        return Err(PgError::new(
            SqlState::INVALID_BINARY_REPRESENTATION,
            format!("invalid multirange range count: {count}"),
        ));
    }
    // PostgreSQL allocates one pointer per announced range before it reads any of them.
    let size = 8 * i64::from(count);
    if size > 0x3fff_ffff {
        return Err(PgError::internal(format!("invalid memory alloc request size {size}")));
    }
    let mut ranges = Vec::new();
    for _ in 0..count {
        if let Datum::Range(r) = range_recv(ctx, range_ty, msg.field()?)? {
            ranges.push(*r);
        }
    }
    msg.finish()?;
    Ok(Datum::Multirange(Box::new(make_multirange(ctx.env, ty.oid, ranges)?)))
}

/// `multirange_send`
pub(crate) fn multirange_send(ctx: &IoCtx, d: &Datum) -> Result<Vec<u8>> {
    let m: &Multirange = multirange_arg(d)?;
    let mut out = (m.ranges.len() as i32).to_be_bytes().to_vec();
    for r in &m.ranges {
        put_field(&mut out, &range_bytes(ctx, r)?)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::IoConfig;
    use crate::oids;

    #[test]
    fn multirange_recv_rejects_negative_count_with_22p03() {
        let env = crate::registry::builtin_env();
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(env, &cfg);
        let ty = TypeId::of(oids::INT4MULTIRANGE);
        for bad_count in [-1i32, -42, i32::MIN] {
            let err = multirange_recv(&ctx, ty, &bad_count.to_be_bytes()).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::INVALID_BINARY_REPRESENTATION);
        }
    }
}
