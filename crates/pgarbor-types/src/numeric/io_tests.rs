use super::*;
use crate::context::IoConfig;
use crate::registry::builtin_env;
use crate::typmod::numeric_typmod;

fn rt(s: &str) -> String {
    format_numeric(&parse_numeric(s).unwrap()).unwrap()
}

#[test]
fn text_input() {
    assert_eq!(rt("1.50"), "1.50");
    assert_eq!(rt("1e3"), "1000");
    assert_eq!(rt("1.50e1"), "15.0");
    assert_eq!(rt(" -0.0 "), "0.0");
    assert_eq!(rt("1e-3"), "0.001");
    assert_eq!(rt(".5"), "0.5");
    assert_eq!(rt("5."), "5");
    assert_eq!(rt("1_000.000_1"), "1000.0001");
    assert_eq!(rt("0x1F"), "31");
    assert_eq!(rt("-0b101"), "-5");
    assert_eq!(rt("0o17"), "15");
    assert_eq!(rt("NaN"), "NaN");
    assert_eq!(rt(" nan "), "NaN");
    assert_eq!(rt("-Infinity"), "-Infinity");
    assert_eq!(rt("inf"), "Infinity");
    assert_eq!(rt("+INF"), "Infinity");
    assert_eq!(rt("0e100"), "0");
}

#[test]
fn text_errors() {
    for bad in ["x", "", "-NaN", "1.2.3", "1e", "1_", ".", "0x", "1 2", "1._5"] {
        let e = parse_numeric(bad).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION, "{bad}");
        assert_eq!(e.message, format!("invalid input syntax for type numeric: \"{bad}\""));
    }
    let e = parse_numeric("1e2000000000").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    assert_eq!(e.message, "value overflows numeric format");
}

#[test]
fn typmod() {
    let tm = numeric_typmod(4, 2);
    let e = apply_typmod(parse_numeric("123.456").unwrap(), tm).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    assert_eq!(e.message, "numeric field overflow");
    assert_eq!(
        e.detail.as_deref(),
        Some("A field with precision 4, scale 2 must round to an absolute value less than 10^2.")
    );
    let e = apply_typmod(Numeric::PosInf, numeric_typmod(3, 1)).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("A field with precision 3, scale 1 cannot hold an infinite value."));
    let r = apply_typmod(parse_numeric("1.005").unwrap(), numeric_typmod(5, 2)).unwrap();
    assert_eq!(format_numeric(&r).unwrap(), "1.01");
    let r = apply_typmod(parse_numeric("123").unwrap(), numeric_typmod(2, -1)).unwrap();
    assert_eq!(format_numeric(&r).unwrap(), "120");
    let r = apply_typmod(parse_numeric("5").unwrap(), numeric_typmod(3, 2)).unwrap();
    assert_eq!(format_numeric(&r).unwrap(), "5.00");
    assert!(apply_typmod(Numeric::NaN, numeric_typmod(3, 1)).unwrap().is_nan());
    assert!(apply_typmod(parse_numeric("0.0001234").unwrap(), numeric_typmod(5, 6)).is_ok());
    assert!(apply_typmod(parse_numeric("0.1234").unwrap(), numeric_typmod(5, 6)).is_err());
    let r = apply_typmod(parse_numeric("12345").unwrap(), -1).unwrap();
    assert_eq!(format_numeric(&r).unwrap(), "12345");
}

#[test]
fn sci() {
    let n = parse_numeric("1234.5").unwrap();
    assert_eq!(format_numeric_sci(&n, 2).unwrap(), "1.23e+03");
    let n = parse_numeric("0.00123").unwrap();
    assert_eq!(format_numeric_sci(&n, 1).unwrap(), "1.2e-03");
    assert_eq!(format_numeric_sci(&Numeric::zero(), 2).unwrap(), "0.00e+00");
}

#[test]
fn binary() {
    let n = parse_numeric("1.50").unwrap();
    assert_eq!(to_binary(&n).unwrap(), vec![0, 2, 0, 0, 0, 0, 0, 2, 0, 1, 0x13, 0x88]);
    for s in ["0", "-12345.6789", "NaN", "Infinity", "-Infinity", "0.5", "0.00001", "100000000", "1.50", "0.00"] {
        let n = parse_numeric(s).unwrap();
        let back = from_binary(&to_binary(&n).unwrap()).unwrap();
        assert_eq!(format_numeric(&back).unwrap(), format_numeric(&n).unwrap(), "{s}");
    }
    assert_eq!(to_binary(&Numeric::zero()).unwrap(), vec![0, 0, 0, 0, 0, 0, 0, 0]);
    let e = from_binary(&[0, 0, 0, 0, 0x12, 0x34, 0, 0]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_BINARY_REPRESENTATION);
    assert_eq!(e.message, "invalid sign in external \"numeric\" value");
    let e = from_binary(&[0, 1, 0, 0, 0, 0, 0, 0, 0x27, 0x10]).unwrap_err();
    assert_eq!(e.message, "invalid digit in external \"numeric\" value");
    let e = from_binary(&[0, 0, 0, 0, 0, 0, 0x40, 0]).unwrap_err();
    assert_eq!(e.message, "invalid scale in external \"numeric\" value");
}

#[test]
fn binary_weight_overflow() {
    // 1e131072 has weight 32768 (> i16::MAX)
    let too_large = Numeric::Finite(BigDecimal::new(BigInt::from(1), -131_072));
    let e = to_binary(&too_large).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    assert_eq!(e.message, "numeric weight exceeds binary format range");

    // 1e-131076 has weight -32769 (< i16::MIN)
    let too_small = Numeric::Finite(BigDecimal::new(BigInt::from(1), 131_076));
    let e = to_binary(&too_small).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    assert_eq!(e.message, "numeric weight exceeds binary format range");

    // Boundary values remain encodable with exact i16 weights.
    let max_w = Numeric::Finite(BigDecimal::new(BigInt::from(1), -131_068));
    let enc_max = to_binary(&max_w).unwrap();
    assert_eq!(&enc_max[2..4], &i16::MAX.to_be_bytes());

    let min_w = Numeric::Finite(BigDecimal::new(BigInt::from(1), 131_072));
    let enc_min = to_binary(&min_w).unwrap();
    assert_eq!(&enc_min[2..4], &i16::MIN.to_be_bytes());
}

#[test]
fn datum_io() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    let ty = TypeId::new(crate::oids::NUMERIC, numeric_typmod(5, 2));
    let d = input(&ctx, ty, "1.005").unwrap();
    assert_eq!(output(&ctx, ty, &d).unwrap(), "1.01");
    let bytes = send(&ctx, ty, &d).unwrap();
    let d2 = recv(&ctx, ty, &bytes).unwrap();
    assert_eq!(output(&ctx, ty, &d2).unwrap(), "1.01");
}
