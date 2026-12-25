//! The types `widget` (a centre and a radius: the values of a `circle`) and `city_budget` (four
//! integers: 16 bytes, held as a `uuid`), with their input and output functions.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_exec::native::NativeCall;
use pgarbor_types::geometry::{Geo, Point};
use pgarbor_types::native_io::{self, NativeType};
use pgarbor_types::{oids, Datum};

use crate::values::{arg, text};

const BAD_WIDGET: &str = "invalid input syntax for type widget";

static WIDGET: NativeType = NativeType {
    input: "widget_in",
    output: "widget_out",
    physical: oids::CIRCLE,
    len: 24,
    parse: widget,
    print: widget_text,
    outright: |e| e.message.starts_with(BAD_WIDGET),
};
static BUDGET: NativeType = NativeType {
    input: "int44in",
    output: "int44out",
    physical: oids::UUID,
    len: 16,
    parse: budget,
    print: budget_text,
    outright: |_| false,
};

pub(crate) fn register() {
    native_io::register(&WIDGET);
    native_io::register(&BUDGET);
}

/// C's `atof` and `%d` read the number a string starts with.
fn leading_number(s: &str, float: bool) -> &str {
    let s = s.trim_start();
    let mut end = 0;
    for (i, c) in s.char_indices() {
        let sign = (c == '+' || c == '-') && (i == 0 || (float && s[..i].ends_with(['e', 'E'])));
        if !(c.is_ascii_digit() || sign || (float && matches!(c, '.' | 'e' | 'E'))) {
            break;
        }
        end = i + 1;
    }
    &s[..end]
}

fn atof(s: &str) -> f64 {
    let mut number = leading_number(s, true);
    while !number.is_empty() {
        if let Ok(v) = number.parse() {
            return v;
        }
        number = &number[..number.len() - 1];
    }
    0.0
}

/// Three numbers, each after the `(` or a comma, up to the first `)`.
fn widget(s: &str) -> Result<Datum> {
    let mut starts = Vec::new();
    for (i, c) in s.char_indices() {
        if starts.len() == 3 || c == ')' {
            break;
        }
        if c == ',' || (c == '(' && starts.is_empty()) {
            starts.push(&s[i + 1..]);
        }
    }
    let &[x, y, radius] = starts.as_slice() else {
        let message = format!("{BAD_WIDGET}: \"{s}\"");
        return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, message));
    };
    let center = Point { x: atof(x), y: atof(y) };
    Ok(Datum::Geo(Box::new(Geo::Circle { center, radius: atof(radius) })))
}

/// `(%g,%g,%g)`
fn widget_text(value: &Datum) -> Result<String> {
    let Datum::Geo(geo) = value else {
        return Err(PgError::internal("not a widget"));
    };
    let Geo::Circle { center, radius } = geo.as_ref() else {
        return Err(PgError::internal("not a widget"));
    };
    let g = |v| pgarbor_types::scalar::float::format_g(v, 6);
    Ok(format!("({},{},{})", g(center.x), g(center.y), g(*radius)))
}

/// `sscanf(s, "%d, %d, %d, %d")`: what is not there is 0.
fn budget(s: &str) -> Result<Datum> {
    let mut bytes = [0u8; 16];
    let mut rest = s;
    for (i, place) in bytes.chunks_exact_mut(4).enumerate() {
        if i > 0 {
            let Some(after) = rest.strip_prefix(',') else { break };
            rest = after;
        }
        rest = rest.trim_start();
        let digits = leading_number(rest, false);
        let Ok(number) = digits.parse::<i64>() else { break };
        place.copy_from_slice(&(number as i32).to_le_bytes());
        rest = &rest[digits.len()..];
    }
    Ok(Datum::Uuid(bytes))
}

fn budget_text(value: &Datum) -> Result<String> {
    let Datum::Uuid(bytes) = value else {
        return Err(PgError::internal("not a city_budget"));
    };
    let numbers: Vec<String> =
        bytes.chunks_exact(4).map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]).to_string()).collect();
    Ok(numbers.join(","))
}

pub(crate) fn widget_in(call: &mut NativeCall) -> Result<Datum> {
    widget(text(call, 0)?)
}

pub(crate) fn widget_out(call: &mut NativeCall) -> Result<Datum> {
    widget_text(arg(call, 0)?).map(Datum::Text)
}

pub(crate) fn int44in(call: &mut NativeCall) -> Result<Datum> {
    budget(text(call, 0)?)
}

pub(crate) fn int44out(call: &mut NativeCall) -> Result<Datum> {
    budget_text(arg(call, 0)?).map(Datum::Text)
}
