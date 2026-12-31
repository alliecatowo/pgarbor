//! `money` operators, casts and `cash_words` (PostgreSQL `cash.c`, `lc_monetary = C`).
//! Values are `Datum::Int8` cents; text and binary I/O live in `crate::extra_types`.
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{Datum, type_mismatch};
use crate::func::{FuncImpl, ScalarFn};
use crate::numeric::{Numeric, arith};
use pgarbor_common::{PgError, Result, SqlState};

fn cash(args: &[Datum], i: usize) -> Result<i64> {
    match args.get(i) {
        Some(Datum::Int8(v)) => Ok(*v),
        Some(other) => Err(type_mismatch("money", other)),
        None => Err(PgError::internal("missing money argument")),
    }
}

fn int(args: &[Datum], i: usize) -> Result<i64> {
    match args.get(i) {
        Some(Datum::Int2(v)) => Ok(i64::from(*v)),
        Some(Datum::Int4(v)) => Ok(i64::from(*v)),
        Some(Datum::Int8(v)) => Ok(*v),
        Some(other) => Err(type_mismatch("integer", other)),
        None => Err(PgError::internal("missing integer argument")),
    }
}

fn float(args: &[Datum], i: usize) -> Result<f64> {
    match args.get(i) {
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        Some(Datum::Float8(v)) => Ok(*v),
        Some(other) => Err(type_mismatch("double precision", other)),
        None => Err(PgError::internal("missing float argument")),
    }
}

fn out_of_range() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "money out of range")
}

fn division_by_zero() -> PgError {
    PgError::new(SqlState::DIVISION_BY_ZERO, "division by zero")
}

fn checked(value: Option<i64>) -> Result<Datum> {
    value.map(Datum::Int8).ok_or_else(out_of_range)
}

/// `float8_mul` / `float8_div` range checks, then `rint` into int64 cents.
fn round_cents(result: f64, inputs_infinite: bool, zero_is_underflow: bool) -> Result<Datum> {
    if result.is_infinite() && !inputs_infinite {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
    }
    if result == 0.0 && zero_is_underflow {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: underflow"));
    }
    let rounded = result.round_ties_even();
    // [-2^63, 2^63): NaN fails both comparisons.
    if !(-9_223_372_036_854_776_000.0..9_223_372_036_854_776_000.0).contains(&rounded) {
        return Err(out_of_range());
    }
    Ok(Datum::Int8(rounded as i64))
}

fn mul_float(c: i64, f: f64) -> Result<Datum> {
    let result = c as f64 * f;
    round_cents(result, f.is_infinite(), result == 0.0 && c != 0 && f != 0.0)
}

fn div_float(c: i64, f: f64) -> Result<Datum> {
    if f == 0.0 && !f.is_nan() {
        return Err(division_by_zero());
    }
    let result = c as f64 / f;
    round_cents(result, false, result == 0.0 && c != 0 && !f.is_infinite())
}

fn mul_int(c: i64, i: i64) -> Result<Datum> {
    checked(c.checked_mul(i))
}

fn div_int(c: i64, i: i64) -> Result<Datum> {
    if i == 0 {
        return Err(division_by_zero());
    }
    checked(c.checked_div(i))
}

const SMALL: [&str; 28] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
    "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

/// Words for 0..=999.
fn number_words(value: u64) -> String {
    let value = (value % 1000) as usize;
    if value <= 20 {
        return SMALL[value].into();
    }
    let tens = |n: usize| SMALL[18 + n / 10];
    let rest = value % 100;
    if rest == 0 {
        return format!("{} hundred", SMALL[value / 100]);
    }
    let prefix = if value > 99 { format!("{} hundred ", SMALL[value / 100]) } else { String::new() };
    if value.is_multiple_of(10) && rest > 10 {
        format!("{prefix}{}", tens(rest))
    } else if rest < 20 {
        let and = if value > 99 { "and " } else { "" };
        format!("{prefix}{and}{}", SMALL[rest])
    } else {
        format!("{prefix}{} {}", tens(rest), SMALL[rest % 10])
    }
}

fn words(value: i64) -> String {
    let cents = value.unsigned_abs();
    let dollars = cents / 100;
    let mut out = String::new();
    for (divisor, name) in [
        (1_000_000_000_000_000, "quadrillion"),
        (1_000_000_000_000, "trillion"),
        (1_000_000_000, "billion"),
        (1_000_000, "million"),
        (1_000, "thousand"),
    ] {
        let group = dollars / divisor % 1000;
        if group != 0 {
            out.push_str(&number_words(group));
            out.push(' ');
            out.push_str(name);
            out.push(' ');
        }
    }
    if !dollars.is_multiple_of(1000) {
        out.push_str(&number_words(dollars % 1000));
    }
    if out.is_empty() {
        out.push_str("zero");
    }
    out.push_str(if dollars == 1 { " dollar and " } else { " dollars and " });
    out.push_str(&number_words(cents % 100));
    out.push_str(if cents % 100 == 1 { " cent" } else { " cents" });
    if value < 0 {
        out.insert_str(0, "minus ");
    }
    if let Some(first) = out.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    out
}

fn to_numeric(value: i64) -> Result<Numeric> {
    let hundred = Numeric::from_i64(100);
    arith::div_scale(&Numeric::from_i64(value), &hundred, 2)
}

fn from_numeric(value: &Numeric) -> Result<Datum> {
    let scaled = arith::mul(value, &Numeric::from_i64(100))?;
    Ok(Datum::Int8(crate::numeric::funcs::to_i64(&scaled)?))
}

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "cash_eq" => |a, _| Ok(Datum::Bool(cash(a, 0)? == cash(a, 1)?)),
        "cash_ne" => |a, _| Ok(Datum::Bool(cash(a, 0)? != cash(a, 1)?)),
        "cash_lt" => |a, _| Ok(Datum::Bool(cash(a, 0)? < cash(a, 1)?)),
        "cash_le" => |a, _| Ok(Datum::Bool(cash(a, 0)? <= cash(a, 1)?)),
        "cash_gt" => |a, _| Ok(Datum::Bool(cash(a, 0)? > cash(a, 1)?)),
        "cash_ge" => |a, _| Ok(Datum::Bool(cash(a, 0)? >= cash(a, 1)?)),
        "cash_cmp" => |a, _| Ok(Datum::Int4(cash(a, 0)?.cmp(&cash(a, 1)?) as i32)),
        "cash_pl" => |a, _| checked(cash(a, 0)?.checked_add(cash(a, 1)?)),
        "cash_mi" => |a, _| checked(cash(a, 0)?.checked_sub(cash(a, 1)?)),
        "cashlarger" => |a, _| Ok(Datum::Int8(cash(a, 0)?.max(cash(a, 1)?))),
        "cashsmaller" => |a, _| Ok(Datum::Int8(cash(a, 0)?.min(cash(a, 1)?))),
        "cash_mul_flt8" | "cash_mul_flt4" => |a, _| mul_float(cash(a, 0)?, float(a, 1)?),
        "flt8_mul_cash" | "flt4_mul_cash" => |a, _| mul_float(cash(a, 1)?, float(a, 0)?),
        "cash_div_flt8" | "cash_div_flt4" => |a, _| div_float(cash(a, 0)?, float(a, 1)?),
        "cash_mul_int8" | "cash_mul_int4" | "cash_mul_int2" => |a, _| mul_int(cash(a, 0)?, int(a, 1)?),
        "int8_mul_cash" | "int4_mul_cash" | "int2_mul_cash" => |a, _| mul_int(cash(a, 1)?, int(a, 0)?),
        "cash_div_int8" | "cash_div_int4" | "cash_div_int2" => |a, _| div_int(cash(a, 0)?, int(a, 1)?),
        "cash_div_cash" => |a, _| {
            let divisor = cash(a, 1)?;
            if divisor == 0 {
                return Err(division_by_zero());
            }
            Ok(Datum::Float8(cash(a, 0)? as f64 / divisor as f64))
        },
        "cash_words" => |a, _| Ok(Datum::Text(words(cash(a, 0)?))),
        "int4_cash" | "int8_cash" => cast_from_int,
        "cash_numeric" => |a, _| Ok(Datum::Numeric(to_numeric(cash(a, 0)?)?)),
        "numeric_cash" => |a, _| match a.first() {
            Some(Datum::Numeric(n)) => from_numeric(n),
            _ => Err(PgError::internal("numeric_cash needs a numeric")),
        },
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// `int4_cash` / `int8_cash`: PostgreSQL multiplies with `int8mul`, so overflow is a bigint error.
fn cast_from_int(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    int(args, 0)?.checked_mul(100).map(Datum::Int8).ok_or_else(|| {
        PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cash_words_follows_postgres() {
        assert_eq!(words(-10101), "Minus one hundred and one dollars and one cent");
        assert_eq!(words(12000), "One hundred twenty dollars and zero cents");
        assert_eq!(words(100_000_050), "One million  dollars and fifty cents");
    }

    #[test]
    fn overflow_and_division_errors() {
        assert_eq!(div_int(i64::MIN, -1).unwrap_err().message, "money out of range");
        assert_eq!(div_int(1, 0).unwrap_err().message, "division by zero");
        assert_eq!(div_float(1, 0.0).unwrap_err().message, "division by zero");
        assert_eq!(mul_float(100, f64::NAN).unwrap_err().message, "money out of range");
        assert_eq!(mul_float(250, 0.5).unwrap(), Datum::Int8(125));
    }
}
