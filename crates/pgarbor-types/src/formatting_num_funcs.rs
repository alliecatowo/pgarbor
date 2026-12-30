use super::keywords::Node;
use super::num_desc::{NumDesc, int_to_roman, parse_num_format};
use super::num_proc::{num_processor_from_char, num_processor_to_char};
use super::{arg, arg_text, lossy};
use crate::context::FuncCtx;
use crate::datum::{Datum, type_mismatch};
use crate::numeric::{self, Numeric, arith, funcs as nfuncs, io as nio};
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// Number to_char / to_number SQL functions
// ---------------------------------------------------------------------------------------------

/// PG's own `%.{prec}f` of a double (`src/port/snprintf.c` spells the non-finite values).
fn c_fixed(v: f64, prec: usize) -> String {
    // PostgreSQL's own printf spells these out, which decides whether they fit the picture.
    if v.is_nan() {
        "NaN".to_string()
    } else if v.is_infinite() {
        if v < 0.0 {
            "-Infinity".to_string()
        } else {
            "Infinity".to_string()
        }
    } else {
        format!("{v:.prec$}")
    }
}

/// C `%+.{prec}e` of a finite double: sign always present, exponent at least two digits.
pub(super) fn c_exp_format(v: f64, prec: usize) -> String {
    let neg = v.is_sign_negative();
    let s = format!("{:.*e}", prec, v.abs());
    let sign = if neg { '-' } else { '+' };
    match s.split_once('e') {
        Some((mant, exp)) => {
            let e: i32 = exp.parse().unwrap_or(0);
            format!(
                "{}{}e{}{:02}",
                sign,
                mant,
                if e < 0 { '-' } else { '+' },
                e.unsigned_abs()
            )
        }
        None => format!("{sign}{s}"),
    }
}

/// Placeholder string for an unprintable EEEE value (`NaN`/`Infinity`): `#` everywhere except the
/// leading space and the decimal point.
fn eeee_overflow_string(num: &NumDesc) -> String {
    let n = (num.pre + num.post + 6).max(2) as usize;
    let mut v = vec![b'#'; n];
    v[0] = b' ';
    let dot = (num.pre + 1) as usize;
    if dot < n {
        v[dot] = b'.';
    }
    lossy(&v)
}

/// Pad (`out_pre_spaces`) or overflow-fill (`#`) the digit string against the picture.
fn layout_numstr(numstr: String, num: &NumDesc) -> (String, i32) {
    let pre_len = numstr.find('.').unwrap_or(numstr.len()) as i32;
    if pre_len < num.pre {
        (numstr, num.pre - pre_len)
    } else if pre_len > num.pre {
        let n = (num.pre + num.post + 1).max(1) as usize;
        let mut v = vec![b'#'; n];
        let dot = num.pre as usize;
        if dot < n {
            v[dot] = b'.';
        }
        (lossy(&v), 0)
    } else {
        (numstr, 0)
    }
}

/// Split a leading '-' off a printed number: (sign byte, digits).
fn split_sign(org: &str) -> (u8, &str) {
    match org.strip_prefix('-') {
        Some(rest) => (b'-', rest),
        None => (b'+', org),
    }
}

fn numeric_pow10(exp: i32) -> Result<Numeric> {
    let ten = Numeric::from_i64(10);
    numeric::transcendental::power(&ten, &Numeric::from_i64(i64::from(exp)))
}

/// Shared tail of the integer paths: sign split, zero-padded decimals, picture overflow.
fn finish_integer(org: String, num: &NumDesc) -> (String, u8, i32) {
    let (sign, body) = split_sign(&org);
    let mut numstr = body.to_string();
    if num.post > 0 {
        numstr.push('.');
        numstr.push_str(&"0".repeat(num.post as usize));
    }
    let (numstr, pre) = layout_numstr(numstr, num);
    (numstr, sign, pre)
}

fn to_char_result(
    nodes: &[Node],
    num: &mut NumDesc,
    numstr: &str,
    pre: i32,
    sign: u8,
) -> Result<Datum> {
    Ok(Datum::Text(num_processor_to_char(
        nodes, num, numstr, pre, sign,
    )?))
}

pub(super) fn int4_to_char(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let value = match arg(args, 0)? {
        Datum::Int4(v) => *v,
        other => return Err(type_mismatch("integer", other)),
    };
    let fmt = arg_text(args, 1)?;
    if fmt.is_empty() {
        return Ok(Datum::text(""));
    }
    let (nodes, mut num) = parse_num_format(fmt)?;
    let (numstr, sign, pre): (String, u8, i32) = if num.is_roman() {
        (int_to_roman(value), 0, 0)
    } else if num.is_eeee() {
        let mut s = c_exp_format(f64::from(value), num.post as usize);
        if s.starts_with('+') {
            s.replace_range(0..1, " ");
        }
        (s, 0, 0)
    } else {
        let mut v = value;
        if num.is_multi() {
            // PostgreSQL 18.7 multiplies with int4mul after dtoi4(10^V): both steps raise
            // "integer out of range" instead of wrapping.
            let p = 10f64.powi(num.multi);
            if p >= 2_147_483_648.0 {
                return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"));
            }
            v = v
                .checked_mul(p as i32)
                .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))?;
            num.pre += num.multi;
        }
        finish_integer(v.to_string(), &num)
    };
    to_char_result(&nodes, &mut num, &numstr, pre, sign)
}

pub(super) fn int8_to_char(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let value = match arg(args, 0)? {
        Datum::Int8(v) => *v,
        other => return Err(type_mismatch("bigint", other)),
    };
    let fmt = arg_text(args, 1)?;
    if fmt.is_empty() {
        return Ok(Datum::text(""));
    }
    let (nodes, mut num) = parse_num_format(fmt)?;
    let (numstr, sign, pre): (String, u8, i32) = if num.is_roman() {
        (int_to_roman(i32::try_from(value).unwrap_or(i32::MAX)), 0, 0)
    } else if num.is_eeee() {
        // Go via numeric to avoid losing precision.
        let org = nio::format_numeric_sci(&Numeric::from_i64(value), num.post)?;
        (
            if org.starts_with('-') {
                org
            } else {
                format!(" {org}")
            },
            0,
            0,
        )
    } else {
        let mut v = value;
        if num.is_multi() {
            let p = 10f64.powi(num.multi);
            let range_err =
                || PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range");
            if p >= 9.223_372_036_854_776e18 {
                return Err(range_err());
            }
            v = v.checked_mul(p as i64).ok_or_else(range_err)?;
            num.pre += num.multi;
        }
        finish_integer(v.to_string(), &num)
    };
    to_char_result(&nodes, &mut num, &numstr, pre, sign)
}

fn float_to_char_impl(value: f64, is_f4: bool, fmt: &str) -> Result<Datum> {
    if fmt.is_empty() {
        return Ok(Datum::text(""));
    }
    let (nodes, mut num) = parse_num_format(fmt)?;
    let dig: i32 = if is_f4 { 6 } else { 15 };
    let (numstr, sign, pre): (String, u8, i32) = if num.is_roman() {
        let r = value.round_ties_even();
        let iv = if !r.is_nan() && (-2_147_483_648.0..2_147_483_648.0).contains(&r) {
            r as i32
        } else {
            i32::MAX
        };
        (int_to_roman(iv), 0, 0)
    } else if num.is_eeee() {
        if value.is_nan() || value.is_infinite() {
            (eeee_overflow_string(&num), 0, 0)
        } else {
            let mut s = c_exp_format(value, num.post as usize);
            if s.starts_with('+') {
                s.replace_range(0..1, " ");
            }
            (s, 0, 0)
        }
    } else {
        let mut val = value;
        if num.is_multi() {
            let m = 10f64.powi(num.multi);
            val = if is_f4 {
                f64::from((value as f32) * (m as f32))
            } else {
                value * m
            };
            num.pre += num.multi;
        }
        let pre_len = c_fixed(val.abs(), 0).len() as i32;
        // Adjust post digits to fit the maximum float digits.
        if pre_len >= dig {
            num.post = 0;
        } else if pre_len + num.post > dig {
            num.post = dig - pre_len;
        }
        let org = c_fixed(val, num.post as usize);
        let (s, body) = split_sign(&org);
        let (n2, p2) = layout_numstr(body.to_string(), &num);
        (n2, s, p2)
    };
    to_char_result(&nodes, &mut num, &numstr, pre, sign)
}

pub(super) fn float4_to_char(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let value = match arg(args, 0)? {
        Datum::Float4(v) => f64::from(*v),
        other => return Err(type_mismatch("real", other)),
    };
    float_to_char_impl(value, true, arg_text(args, 1)?)
}

pub(super) fn float8_to_char(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let value = match arg(args, 0)? {
        Datum::Float8(v) => *v,
        other => return Err(type_mismatch("double precision", other)),
    };
    float_to_char_impl(value, false, arg_text(args, 1)?)
}

pub(super) fn numeric_to_char(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let value = match arg(args, 0)? {
        Datum::Numeric(n) => n,
        other => return Err(type_mismatch("numeric", other)),
    };
    let fmt = arg_text(args, 1)?;
    if fmt.is_empty() {
        return Ok(Datum::text(""));
    }
    let (nodes, mut num) = parse_num_format(fmt)?;
    let (numstr, sign, pre): (String, u8, i32) = if num.is_roman() {
        // Round and convert to int; on overflow just use INT32_MAX (int_to_roman copes).
        (
            int_to_roman(nfuncs::to_i32(value).unwrap_or(i32::MAX)),
            0,
            0,
        )
    } else if num.is_eeee() {
        let org = nio::format_numeric_sci(value, num.post)?;
        if org == "NaN" || org == "Infinity" || org == "-Infinity" {
            (eeee_overflow_string(&num), 0, 0)
        } else if !org.starts_with('-') {
            (format!(" {org}"), 0, 0)
        } else {
            (org, 0, 0)
        }
    } else {
        let mut val = value.clone();
        if num.is_multi() {
            let x = numeric_pow10(num.multi)?;
            val = arith::mul(value, &x)?;
            num.pre += num.multi;
        }
        let x = arith::round(&val, num.post)?;
        let org = nio::format_numeric(&x)?;
        let (s, body) = split_sign(&org);
        let (n2, p2) = layout_numstr(body.to_string(), &num);
        (n2, s, p2)
    };
    to_char_result(&nodes, &mut num, &numstr, pre, sign)
}

pub(super) fn numeric_to_number(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let value = arg_text(args, 0)?;
    let fmt = arg_text(args, 1)?;
    if fmt.is_empty() {
        return Ok(Datum::Null);
    }
    let (nodes, mut num) = parse_num_format(fmt)?;
    let numstr = num_processor_from_char(&nodes, &mut num, value.as_bytes())?;
    let scale = num.post;
    let precision = num.pre + num.multi + scale;
    let mut result = nio::parse_numeric(&numstr)?;
    if (0..=numeric::NUMERIC_MAX_PRECISION).contains(&precision) {
        result = nio::apply_typmod(result, ((precision << 16) | scale) + 4)?;
    }
    if num.is_multi() {
        let x = numeric_pow10(-num.multi)?;
        result = arith::mul(&result, &x)?;
    }
    Ok(Datum::Numeric(result))
}
