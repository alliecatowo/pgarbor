//! Float text formatting helpers (`format_float8`, `format_float4`, `format_g`) for `scalar::float`.
use pgarbor_common::Result;

/// Split Rust `{:e}` output into (sign, digit string without '.', decimal exponent).
fn split_sci(e: &str) -> (&str, String, i32) {
    let (neg, e) = match e.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", e),
    };
    let (m, x) = match e.split_once('e') {
        Some((m, x)) => (m, x.parse::<i32>().unwrap_or(0)),
        None => (e, 0),
    };
    let digits: String = m.chars().filter(|c| *c != '.').collect();
    (neg, digits, x)
}

fn push_exp(out: &mut String, exp: i32) {
    out.push('e');
    out.push(if exp < 0 { '-' } else { '+' });
    let a = exp.unsigned_abs();
    if a < 10 {
        out.push('0');
    }
    out.push_str(&a.to_string());
}

/// Shortest round-trip layout. `sci` is Rust `{:e}` output of a finite value.
fn layout_shortest(sci: &str, fixed_max: i32) -> String {
    let (neg, digits, exp) = split_sci(sci);
    let mut out = String::with_capacity(digits.len() + 8);
    out.push_str(neg);
    if (-4..fixed_max).contains(&exp) {
        if exp >= 0 {
            let int_len = exp as usize + 1;
            if digits.len() <= int_len {
                out.push_str(&digits);
                for _ in digits.len()..int_len {
                    out.push('0');
                }
            } else {
                out.push_str(&digits[..int_len]);
                out.push('.');
                out.push_str(&digits[int_len..]);
            }
        } else {
            out.push_str("0.");
            for _ in 0..(-exp - 1) {
                out.push('0');
            }
            out.push_str(&digits);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        push_exp(&mut out, exp);
    }
    out
}

/// A finite, positive binary float as `mantissa * 2^exponent`, with whether the gap below it is half
/// the gap above (a power of two above the smallest binade).
fn parts(bits: u64, mantissa_bits: u32, exponent_mask: u64, bias: i32) -> (u64, i32, bool) {
    let fraction = bits & ((1 << mantissa_bits) - 1);
    let biased = (bits >> mantissa_bits) & exponent_mask;
    let exponent = biased.max(1) as i32 - bias - mantissa_bits as i32;
    let mantissa = if biased == 0 { fraction } else { fraction | (1 << mantissa_bits) };
    (mantissa, exponent, fraction == 0 && biased > 1)
}

/// Whether the decimal `digits * 10^ten` is exactly `odd * 2^two`.
fn decimal_equals(digits: u64, ten: i32, odd: u64, two: i32) -> bool {
    let Some(shift) = two.checked_sub(ten).and_then(|s| u32::try_from(s).ok()) else {
        return false;
    };
    let Some(five) = 5u128.checked_pow(ten.unsigned_abs()) else {
        return false;
    };
    let (mut left, mut right) = (u128::from(digits), u128::from(odd));
    if ten >= 0 {
        match left.checked_mul(five) {
            Some(v) => left = v,
            None => return false,
        }
    } else {
        match right.checked_mul(five) {
            Some(v) => right = v,
            None => return false,
        }
    }
    shift < 128 && right.leading_zeros() >= shift && left == right << shift
}

/// PostgreSQL's shortest form of a finite float, in `{:e}` layout. Unlike Rust it never picks a
/// decimal lying exactly halfway to a neighbouring float, although that would read back as `v`
/// under round-half-even. `reads_back` says whether a text parses to `v`.
fn shortest_inside(sci: String, value: (u64, i32, bool), round: impl Fn(usize) -> String, reads_back: impl Fn(&str) -> bool) -> String {
    let (mantissa, exponent, narrow_below) = value;
    // Zero has no neighbour to sit halfway to.
    if mantissa == 0 {
        return sci;
    }
    let on_boundary = |digits: u64, ten: i32| {
        let above = (2 * mantissa + 1, exponent - 1);
        let below = if narrow_below { (4 * mantissa - 1, exponent - 2) } else { (2 * mantissa - 1, exponent - 1) };
        decimal_equals(digits, ten, above.0, above.1) || decimal_equals(digits, ten, below.0, below.1)
    };
    let decompose = |text: &str| {
        let (sign, digits, exp) = split_sci(text);
        let ten = exp - (digits.len() as i32 - 1);
        (sign.to_string(), digits.parse::<u64>().unwrap_or(0), ten, digits.len())
    };
    let (_, digits, ten, length) = decompose(&sci);
    if !on_boundary(digits, ten) {
        // Between two equally near candidates PostgreSQL takes the even one, as exact rounding does.
        let nearest = round(length);
        if nearest != sci {
            let (_, digits, ten, _) = decompose(&nearest);
            if digits % 10 != 0 && !on_boundary(digits, ten) && reads_back(&nearest) {
                return nearest;
            }
        }
        return sci;
    }
    for precision in length..=17 {
        let (sign, digits, ten, _) = decompose(&round(precision));
        for candidate in [digits, digits + 1, digits.saturating_sub(1)] {
            if candidate == 0 || on_boundary(candidate, ten) {
                continue;
            }
            let mut text = candidate.to_string();
            let exp = ten + text.len() as i32 - 1;
            text.truncate(text.trim_end_matches('0').len());
            if text.len() > 1 {
                text.insert(1, '.');
            }
            let out = format!("{sign}{text}e{exp}");
            if reads_back(&out) {
                return out;
            }
        }
    }
    sci
}

fn shortest_f64(v: f64) -> String {
    shortest_inside(
        format!("{v:e}"),
        parts(v.to_bits(), 52, 0x7ff, 1023),
        |p| format!("{:.*e}", p - 1, v),
        |text| text.parse::<f64>().is_ok_and(|read| read == v),
    )
}

fn shortest_f32(v: f32) -> String {
    shortest_inside(
        format!("{v:e}"),
        parts(u64::from(v.to_bits()), 23, 0xff, 127),
        |p| format!("{:.*e}", p - 1, v),
        |text| text.parse::<f32>().is_ok_and(|read| read == v),
    )
}

/// Emulate C `%.{p}g` for a finite double.
pub fn format_g(v: f64, p: usize) -> String {
    let p = p.max(1);
    let sci = format!("{:.*e}", p - 1, v);
    let (neg, digits, x) = split_sci(&sci);
    if x < -4 || x >= p as i32 {
        let d = digits.trim_end_matches('0');
        let d = if d.is_empty() { "0" } else { d };
        let mut out = String::new();
        out.push_str(neg);
        out.push_str(&d[..1]);
        if d.len() > 1 {
            out.push('.');
            out.push_str(&d[1..]);
        }
        push_exp(&mut out, x);
        out
    } else {
        let decimals = (p as i32 - 1 - x).max(0) as usize;
        let mut f = format!("{:.*}", decimals, v);
        if f.contains('.') {
            let keep = f.trim_end_matches('0').trim_end_matches('.').len();
            f.truncate(keep);
        }
        f
    }
}

/// Format a float8 per module rules under `extra_float_digits`.
/// Example: `format_float8(1e15, 1)` → `"1e+15"`.
// CONTRACT
pub fn format_float8(v: f64, extra_float_digits: i32) -> Result<String> {
    if v.is_nan() {
        return Ok("NaN".to_string());
    }
    if v.is_infinite() {
        return Ok(if v < 0.0 { "-Infinity" } else { "Infinity" }.to_string());
    }
    if extra_float_digits > 0 {
        Ok(layout_shortest(&shortest_f64(v), 15))
    } else {
        Ok(format_g(v, (15 + extra_float_digits).max(1) as usize))
    }
}

/// Format a float4 per module rules under `extra_float_digits`.
// CONTRACT
pub fn format_float4(v: f32, extra_float_digits: i32) -> Result<String> {
    if v.is_nan() {
        return Ok("NaN".to_string());
    }
    if v.is_infinite() {
        return Ok(if v < 0.0 { "-Infinity" } else { "Infinity" }.to_string());
    }
    if extra_float_digits > 0 {
        Ok(layout_shortest(&shortest_f32(v), 6))
    } else {
        Ok(format_g(v as f64, (6 + extra_float_digits).max(1) as usize))
    }
}
