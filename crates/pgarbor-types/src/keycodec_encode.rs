use super::*;

/// Encode the BODY of a non-NULL value of type `oid` (domains are followed here).
pub(super) fn encode_body(
    env: &dyn TypeEnv,
    oid: Oid,
    d: &Datum,
    declared_elems: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let base = registry::base_type(env, oid);
    match base {
        oids::BOOL => match d {
            Datum::Bool(v) => out.push(*v as u8),
            _ => return Err(type_mismatch("bool", d)),
        },
        oids::INT2 => match d {
            Datum::Int2(v) => put_i16(out, *v),
            _ => return Err(type_mismatch("int2", d)),
        },
        oids::INT4 => match d {
            Datum::Int4(v) => put_i32(out, *v),
            _ => return Err(type_mismatch("int4", d)),
        },
        oids::INT8 | oids::MONEY => match d {
            Datum::Int8(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("int8", d)),
        },
        oids::XID8 | oids::PG_LSN | oids::TID => match d {
            Datum::Int8(v) => out.extend_from_slice(&(*v as u64).to_be_bytes()),
            _ => return Err(type_mismatch("int8", d)),
        },
        oids::CHAR => match d {
            Datum::Char(v) => out.push(*v),
            _ => return Err(type_mismatch("char", d)),
        },
        oids::FLOAT4 => match d {
            Datum::Float4(v) => put_f32(out, *v),
            _ => return Err(type_mismatch("float4", d)),
        },
        oids::FLOAT8 => match d {
            Datum::Float8(v) => put_f64(out, *v),
            _ => return Err(type_mismatch("float8", d)),
        },
        oids::NUMERIC => match d {
            Datum::Numeric(n) => put_numeric(out, n),
            _ => return Err(type_mismatch("numeric", d)),
        },
        oids::TEXT | oids::VARCHAR | oids::NAME | oids::UNKNOWN | oids::CSTRING | oids::PG_NODE_TREE
        | oids::ACLITEM => match d {
            Datum::Text(s) => put_text(env, out, s)?,
            _ => return Err(type_mismatch("text", d)),
        },
        oids::BPCHAR => match d {
            Datum::Text(s) => put_text(env, out, s.trim_end_matches(' '))?,
            _ => return Err(type_mismatch("bpchar", d)),
        },
        oids::BYTEA => match d {
            Datum::Bytea(b) => put_bytes(out, b),
            _ => return Err(type_mismatch("bytea", d)),
        },
        oids::BIT | oids::VARBIT => match d {
            Datum::Bits(bits) => {
                put_bytes(out, bits.bytes());
                out.extend_from_slice(&bits.len().to_be_bytes());
            }
            _ => return Err(type_mismatch("bit string", d)),
        },
        oids::UUID => match d {
            Datum::Uuid(u) => out.extend_from_slice(u),
            _ => return Err(type_mismatch("uuid", d)),
        },
        oids::INET | oids::CIDR => match d {
            Datum::Inet(v) => v.sort_key(out),
            _ => return Err(type_mismatch("inet", d)),
        },
        oids::MACADDR => match d {
            Datum::MacAddr(v) => out.extend_from_slice(v),
            _ => return Err(type_mismatch("macaddr", d)),
        },
        oids::MACADDR8 => match d {
            Datum::MacAddr8(v) => out.extend_from_slice(v),
            _ => return Err(type_mismatch("macaddr8", d)),
        },
        oids::DATE => match d {
            Datum::Date(v) => put_i32(out, *v),
            _ => return Err(type_mismatch("date", d)),
        },
        oids::TIME => match d {
            Datum::Time(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("time", d)),
        },
        oids::TIMETZ => match d {
            Datum::TimeTz(t, zone) => {
                put_i64(out, t.saturating_add((*zone as i64) * 1_000_000));
                put_i32(out, *zone);
            }
            _ => return Err(type_mismatch("timetz", d)),
        },
        oids::TIMESTAMP => match d {
            Datum::Timestamp(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("timestamp", d)),
        },
        oids::TIMESTAMPTZ => match d {
            Datum::TimestampTz(v) => put_i64(out, *v),
            _ => return Err(type_mismatch("timestamptz", d)),
        },
        oids::INTERVAL => match d {
            Datum::Interval(iv) => {
                out.extend_from_slice(&((iv.cmp_span() as u128) ^ SIGN128).to_be_bytes());
            }
            _ => return Err(type_mismatch("interval", d)),
        },
        oids::TSVECTOR => match d {
            Datum::TsVector(v) => v.key_body(out),
            _ => return Err(type_mismatch("tsvector", d)),
        },
        oids::TSQUERY => match d {
            Datum::TsQuery(q) => q.key_body(out),
            _ => return Err(type_mismatch("tsquery", d)),
        },
        oids::JSONB => match d {
            Datum::Jsonb(j) => put_jsonb(out, j, true),
            _ => return Err(type_mismatch("jsonb", d)),
        },
        oids::OID | oids::REGPROC | oids::REGPROCEDURE | oids::REGOPER | oids::REGOPERATOR | oids::REGCLASS
        | oids::REGTYPE | oids::REGROLE | oids::REGNAMESPACE | oids::REGCOLLATION | oids::REGCONFIG
        | oids::REGDICTIONARY | oids::XID | oids::CID => match d {
            Datum::Oid(v) => out.extend_from_slice(&v.to_be_bytes()),
            _ => return Err(type_mismatch("oid", d)),
        },
        oids::JSON | oids::XML | oids::POINT | oids::LSEG | oids::PATH | oids::BOX | oids::POLYGON | oids::LINE
        | oids::CIRCLE => return Err(unorderable(env, base)),
        oids::RECORD => {
            return Err(PgError::unimplemented("TYP-50", "using a record of unknown column types as a key"));
        }
        _ => {
            let info = match env.type_info(base) {
                Some(i) => i,
                None => return Err(PgError::internal(format!("cache lookup failed for type {base}"))),
            };
            if info.is_enum() {
                match d {
                    Datum::Text(label) => {
                        let order = enum_type::label_sort_order(env, base, label)?;
                        put_f32(out, order);
                    }
                    _ => return Err(type_mismatch("enum label", d)),
                }
            } else if info.is_array() {
                match d {
                    Datum::Array(a) => {
                        // An array column keeps the element type it stores. Fields of a record or
                        // composite compare by their declared type, whatever the array stores.
                        let elem = if declared_elems || a.elem == 0 { info.elem } else { a.elem };
                        put_array(env, a, elem, declared_elems, out)?;
                    }
                    _ => return Err(type_mismatch("array", d)),
                }
            } else if info.is_composite() {
                match d {
                    Datum::Record(fields) => put_record(env, base, fields, declared_elems, out)?,
                    _ => return Err(type_mismatch("record", d)),
                }
            } else if info.is_range() || info.is_multirange() {
                match d {
                    Datum::Range(r) => put_range(env, r, declared_elems, out)?,
                    Datum::Multirange(m) => {
                        for r in &m.ranges {
                            out.push(0x02);
                            put_range(env, r, declared_elems, out)?;
                        }
                        out.push(0x01);
                    }
                    _ => return Err(type_mismatch("range", d)),
                }
            } else if let Some(order) = env.type_order(base) {
                match d {
                    Datum::Text(value) => {
                        let key = order.key(env.database_text().ctype, value)?;
                        // citext sorts by the collation; its own bytes then tell unequal values apart.
                        if order == Order::Citext
                            && let TextOrder::Icu(c) = env.text_order() {
                                put_bytes(out, &c.sort_key(&String::from_utf8_lossy(&key)));
                            }
                        encode_body(env, oids::BYTEA, &Datum::Bytea(key), declared_elems, out)?;
                    }
                    _ => return Err(type_mismatch("text", d)),
                }
            } else {
                return Err(PgError::unimplemented(
                    "TYP-50",
                    format!("index key encoding of type {}", info.name),
                ));
            }
        }
    }
    Ok(())
}

fn put_array(env: &dyn TypeEnv, a: &Array, elem: Oid, declared_elems: bool, out: &mut Vec<u8>) -> Result<()> {
    put_items(a, out, |item, out| encode_body(env, elem, item, declared_elems, out))
}

/// The items of an array, each written by `put`, then its dimensions.
pub(super) fn put_items(a: &Array, out: &mut Vec<u8>, mut put: impl FnMut(&Datum, &mut Vec<u8>) -> Result<()>) -> Result<()> {
    for item in &a.items {
        out.push(0x02);
        if item.is_null() {
            out.push(0xFF);
        } else {
            out.push(0x80);
            put(item, out)?;
        }
    }
    out.push(0x01);
    out.push(a.dims.len().min(255) as u8);
    // PG array_cmp: all dimension lengths first, then all lower bounds.
    for (len, _) in &a.dims {
        put_i32(out, *len);
    }
    for (_, lb) in &a.dims {
        put_i32(out, *lb);
    }
    Ok(())
}

fn put_range(env: &dyn TypeEnv, r: &Range, declared_elems: bool, out: &mut Vec<u8>) -> Result<()> {
    let Some((lower, upper)) = &r.bounds else {
        out.push(0x00);
        return Ok(());
    };
    let info = range_info(env, r.type_oid)?;
    let subtype = info.subtype;
    out.push(0x01);
    // The bounds are ordered by the collation of the range type, whatever that of the column.
    with_collation(env, info.collation, |env| {
    match &lower.value {
        None => out.push(0x00),
        Some(v) => {
            out.push(0x01);
            encode_body(env, subtype, v, declared_elems, out)?;
            out.push(u8::from(!lower.inclusive));
        }
    }
    match &upper.value {
        None => out.push(0x02),
        Some(v) => {
            out.push(0x01);
            encode_body(env, subtype, v, declared_elems, out)?;
            out.push(u8::from(upper.inclusive));
        }
    }
        Ok(())
    })
}

fn put_record(
    env: &dyn TypeEnv,
    type_oid: Oid,
    value: &Record,
    declared_elems: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    // An attribute the value was made without counts as NULL, as in a comparison.
    for ((ty, collation), v) in crate::record_version::attributes_as(env, type_oid, value, |f| (f.type_id, f.collation))? {
        // Composite keys outside an anonymous record are persisted: their encoding must not change.
        with_collation(env, collation, |env| {
            encode_typed_value(env, &KeyColumn::asc(ty), v, declared_elems, out)
        })?;
    }
    Ok(())
}

const J_EMPTY_ARRAY: u8 = 0x00;
const J_NULL: u8 = 0x10;
const J_STRING: u8 = 0x20;
const J_NUMBER: u8 = 0x30;
const J_BOOL: u8 = 0x40;
const J_ARRAY: u8 = 0x50;
const J_OBJECT: u8 = 0x60;

fn put_jsonb(out: &mut Vec<u8>, j: &Jsonb, top: bool) {
    match j {
        Jsonb::Null => out.push(J_NULL),
        Jsonb::String(s) => {
            out.push(J_STRING);
            put_bytes(out, s.as_bytes());
        }
        Jsonb::Number(n) => {
            out.push(J_NUMBER);
            put_numeric(out, n);
        }
        Jsonb::Bool(b) => {
            out.push(J_BOOL);
            out.push(*b as u8);
        }
        Jsonb::Array(items) => {
            out.push(if top && items.is_empty() { J_EMPTY_ARRAY } else { J_ARRAY });
            out.extend_from_slice(&(items.len() as u32).to_be_bytes());
            for it in items {
                put_jsonb(out, it, false);
            }
        }
        Jsonb::Object(pairs) => {
            out.push(J_OBJECT);
            out.extend_from_slice(&(pairs.len() as u32).to_be_bytes());
            for (k, v) in pairs {
                put_bytes(out, k.as_bytes());
                put_jsonb(out, v, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::cmp_sort;
    use crate::datum::Interval;
    use crate::numeric::bigdecimal::BigDecimal;
    use pgarbor_common::SqlState;
    use proptest::prelude::*;
    use std::cmp::Ordering;

    #[test]
    fn ordinary_array_key_keeps_runtime_element_encoding() {
        let array = Datum::array(Array::from_vec(oids::TEXT, vec![Datum::text("x ")]));
        let declared = enc(TypeId::of(oids::BPCHAR_ARRAY), &array, false, false);
        assert_eq!(declared, enc(TypeId::of(oids::TEXT_ARRAY), &array, false, false));
        let unpadded = Datum::array(Array::from_vec(oids::TEXT, vec![Datum::text("x")]));
        assert_ne!(declared, enc(TypeId::of(oids::BPCHAR_ARRAY), &unpadded, false, false));
    }

    #[test]
    fn array_without_an_element_oid_uses_the_column_element_type() {
        let array = |elem| Datum::array(Array::from_vec(elem, vec![Datum::Int4(1)]));
        let ty = TypeId::of(oids::INT4_ARRAY);
        assert_eq!(enc(ty, &array(0), false, false), enc(ty, &array(oids::INT4), false, false));
    }

    #[test]
    fn shaped_record_array_key_uses_declared_element_comparison() {
        let ty = anon_record::record_type(env(), [TypeId::of(oids::BPCHAR_ARRAY)]).unwrap();
        let key = |value: &str| {
            let array = Array::from_vec(oids::TEXT, vec![Datum::text(value)]);
            encode_key_vec(env(), &[KeyColumn::asc(ty)], &[Datum::record(vec![Datum::array(array)])]).unwrap()
        };
        assert_eq!(key("x "), key("x"));
    }

    #[test]
    fn record_of_another_width_than_its_descriptor_has_no_shape() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::INT4]).unwrap();
        for fields in [vec![Datum::Int4(1)], vec![Datum::Int4(1); 3]] {
            let err = encode_value(env(), &KeyColumn::asc(ty), &Datum::record(fields), &mut Vec::new()).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        }
    }

    #[test]
    fn hash_key_falls_back_for_mismatched_anonymous_records() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::INT4]).unwrap();
        let cols = [KeyColumn::asc(ty)];
        assert!(has_record_key(env(), &cols));
        assert!(!has_record_key(env(), &[KeyColumn::asc(TypeId::INT4)]));
        // Matching shape encodes normally.
        let matching = Datum::record(vec![Datum::Int4(1), Datum::Int4(2)]);
        assert_eq!(
            try_encode_hash_key_vec(env(), &cols, std::slice::from_ref(&matching)).unwrap(),
            Some(encode_key_vec(env(), &cols, std::slice::from_ref(&matching)).unwrap()),
        );
        // Wrong column count or dissimilar field type falls back to pairwise comparison.
        for val in [
            Datum::record(vec![Datum::Int4(1)]),
            Datum::record(vec![Datum::Int4(1), Datum::Int8(2)]),
            Datum::record(vec![Datum::Int4(1), Datum::text("x")]),
        ] {
            assert_eq!(try_encode_hash_key_vec(env(), &cols, &[val]).unwrap(), None);
        }
        // Unshaped record falls back too.
        let unshaped = [KeyColumn::asc(TypeId::RECORD)];
        assert!(has_record_key(env(), &unshaped));
        assert_eq!(try_encode_hash_key_vec(env(), &unshaped, &[matching]).unwrap(), None);
        // Missing comparison function (42883) still propagates as an error.
        let with_json = [KeyColumn::asc(anon_record::record_type(env(), [TypeId::INT4, TypeId::of(oids::JSON)]).unwrap())];
        let err = try_encode_hash_key_vec(env(), &with_json, &[Datum::record(vec![Datum::Int4(1), Datum::Null])]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);
    }

    #[test]
    fn shaped_record_rejects_incompatible_fields_without_appending_a_partial_key() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::INT4]).unwrap();
        let mut out = vec![42];
        for fields in [vec![Datum::Int4(1)], vec![Datum::Int4(1), Datum::Int8(2)]] {
            assert!(encode_value(env(), &KeyColumn::asc(ty), &Datum::record(fields), &mut out).is_err());
            assert_eq!(out, [42]);
        }
    }

    #[test]
    fn shaped_record_needs_a_comparison_for_a_null_column_too() {
        let ty = anon_record::record_type(env(), [TypeId::INT4, TypeId::of(oids::JSON)]).unwrap();
        let mut out = vec![42];
        let value = Datum::record(vec![Datum::Int4(1), Datum::Null]);
        let err = encode_value(env(), &KeyColumn::asc(ty), &value, &mut out).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(out, [42]);
    }

    fn env() -> &'static dyn TypeEnv {
        registry::builtin_env()
    }

    fn enc(ty: TypeId, d: &Datum, desc: bool, nf: bool) -> Vec<u8> {
        let col = KeyColumn { ty, desc, nulls_first: nf, collation: 0 };
        encode_key_vec(env(), &[col], std::slice::from_ref(d)).unwrap()
    }

    fn num(s: &str) -> Datum {
        Datum::Numeric(Numeric::from_decimal(s.parse::<BigDecimal>().unwrap()))
    }

    fn check_pair(ty: TypeId, a: &Datum, b: &Datum) {
        for &(desc, nf) in &[(false, false), (false, true), (true, false), (true, true)] {
            let want = cmp_sort(env(), ty, a, b, desc, nf).unwrap();
            let ea = enc(ty, a, desc, nf);
            let eb = enc(ty, b, desc, nf);
            assert_eq!(ea.cmp(&eb), want, "{a:?} vs {b:?} desc={desc} nf={nf}");
        }
        let want = cmp_sort(env(), ty, a, b, false, false).unwrap();
        assert_eq!(enc(ty, a, false, false) == enc(ty, b, false, false), want == Ordering::Equal);
    }

    #[test]
    fn acceptance_basics() {
        assert_eq!(enc(TypeId::INT4, &Datum::Int4(-1), false, false), vec![0x80, 0x7f, 0xff, 0xff, 0xff]);
        assert_eq!(enc(TypeId::INT4, &Datum::Null, false, false), vec![0xFF]);
        assert_eq!(enc(TypeId::INT4, &Datum::Null, false, true), vec![0x00]);
        assert_eq!(enc(TypeId::NUMERIC, &num("1.0"), false, false), enc(TypeId::NUMERIC, &num("1.00"), false, false));
        assert_eq!(enc(TypeId::NUMERIC, &num("100"), false, false), enc(TypeId::NUMERIC, &num("1E+2"), false, false));
        let a = enc(TypeId::TEXT, &Datum::text("a"), false, false);
        let a0 = enc(TypeId::TEXT, &Datum::text("a\0"), false, false);
        let ab = enc(TypeId::TEXT, &Datum::text("ab"), false, false);
        assert!(a < a0 && a0 < ab);
        let lo = enc(TypeId::INT4, &Datum::Int4(1), true, false);
        let hi = enc(TypeId::INT4, &Datum::Int4(2), true, false);
        assert!(hi < lo);
    }

    #[test]
    fn equal_values_encode_equal() {
        let f = |v: f64| enc(TypeId::FLOAT8, &Datum::Float8(v), false, false);
        assert_eq!(f(-0.0), f(0.0));
        assert_eq!(f(f64::NAN), f(-f64::NAN));
        assert!(f(f64::INFINITY) < f(f64::NAN));
        let iv = |m, d| enc(TypeId::INTERVAL, &Datum::Interval(Interval::new(m, d, 0)), false, false);
        assert_eq!(iv(1, 0), iv(0, 30));
        let bp = |s: &str| enc(TypeId::BPCHAR, &Datum::text(s), false, false);
        assert_eq!(bp("a "), bp("a"));
    }

    #[test]
    fn numeric_order() {
        let vals = ["-Infinity", "-100.5", "-1", "-0.01", "0", "0.001", "0.5", "1", "1.5", "10", "123456", "Infinity", "NaN"];
        let mk = |s: &str| match s {
            "-Infinity" => Datum::Numeric(Numeric::NegInf),
            "Infinity" => Datum::Numeric(Numeric::PosInf),
            "NaN" => Datum::Numeric(Numeric::NaN),
            _ => num(s),
        };
        let encs: Vec<Vec<u8>> = vals.iter().map(|s| enc(TypeId::NUMERIC, &mk(s), false, false)).collect();
        for w in encs.windows(2) {
            assert!(w[0] < w[1]);
        }
    }

    #[test]
    fn reproducing_columns_read_their_values_back() {
        let values = [
            (oids::BOOL, vec![Datum::Bool(true), Datum::Bool(false)]),
            (oids::INT2, vec![Datum::Int2(i16::MIN), Datum::Int2(-1), Datum::Int2(i16::MAX)]),
            (oids::INT4, vec![Datum::Int4(i32::MIN), Datum::Int4(0), Datum::Int4(7)]),
            (oids::INT8, vec![Datum::Int8(i64::MIN), Datum::Int8(-9), Datum::Int8(i64::MAX)]),
            (oids::OID, vec![Datum::Oid(0), Datum::Oid(u32::MAX)]),
            (oids::CHAR, vec![Datum::Char(0), Datum::Char(255)]),
            (oids::TEXT, vec![Datum::Text(String::new()), Datum::Text("a\u{0}b".into()), Datum::Text("\u{ff}z ".into())]),
            (oids::BYTEA, vec![Datum::Bytea(vec![0, 1, 0xFF, 0]), Datum::Bytea(Vec::new())]),
            (oids::UUID, vec![Datum::Uuid([0xA5; 16])]),
            (oids::DATE, vec![Datum::Date(-1), Datum::Date(i32::MAX)]),
            (oids::TIME, vec![Datum::Time(86_400_000_000)]),
            (oids::TIMESTAMP, vec![Datum::Timestamp(-5)]),
            (oids::TIMESTAMPTZ, vec![Datum::TimestampTz(5)]),
        ];
        for (oid, datums) in values {
            for (desc, nulls_first) in [(false, false), (true, true), (true, false), (false, true)] {
                let col = KeyColumn { ty: TypeId::of(oid), desc, nulls_first, collation: 0 };
                assert!(reproduces(env(), &col));
                for value in datums.iter().chain([&Datum::Null]) {
                    let mut key = enc(col.ty, value, desc, nulls_first);
                    key.push(0x5A);
                    let mut rest = key.as_slice();
                    assert_eq!(&decode_value(env(), &col, &mut rest).unwrap(), value);
                    assert_eq!(rest, [0x5A], "{oid} {value:?}");
                }
            }
        }
        for oid in [oids::NUMERIC, oids::FLOAT8, oids::BPCHAR, oids::INTERVAL, oids::JSONB, oids::TIMETZ] {
            assert!(!reproduces(env(), &KeyColumn::asc(TypeId::of(oid))));
        }
        assert!(!reproduces(env(), &KeyColumn::asc(TypeId::of(oids::TEXT)).collated(16500)));
    }

    #[test]
    fn a_damaged_key_is_reported() {
        let col = KeyColumn::asc(TypeId::of(oids::INT4));
        for bytes in [&[][..], &[0x80, 1, 2][..], &[0x33, 0, 0, 0, 0][..]] {
            let mut rest = bytes;
            assert_eq!(decode_value(env(), &col, &mut rest).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);
        }
    }

    #[test]
    fn unorderable_json() {
        let col = KeyColumn::asc(TypeId::JSON);
        let e = encode_key_vec(env(), &[col], &[Datum::Json("1".into())]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(e.message, "could not identify an ordering operator for type json");
    }

    #[test]
    fn prefix_keys() {
        let cols = [KeyColumn::asc(TypeId::INT4), KeyColumn::desc(TypeId::TEXT)];
        let full = encode_key_vec(env(), &cols, &[Datum::Int4(1), Datum::text("x")]).unwrap();
        let pre = encode_key_vec(env(), &cols, &[Datum::Int4(1)]).unwrap();
        assert!(full.starts_with(&pre));
        assert!(encode_key_vec(env(), &cols[..1], &[Datum::Int4(1), Datum::Int4(2)]).is_err());
    }

    fn arb_f64() -> impl Strategy<Value = f64> {
        prop_oneof![
            any::<f64>(),
            Just(0.0),
            Just(-0.0),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
            (-5i32..5).prop_map(|v| v as f64),
        ]
    }

    fn nullable(s: impl Strategy<Value = Datum> + 'static) -> impl Strategy<Value = Datum> {
        prop_oneof![1 => Just(Datum::Null), 9 => s]
    }

    proptest! {
        #[test]
        fn ints(a in nullable(any::<i32>().prop_map(Datum::Int4)), b in nullable(any::<i32>().prop_map(Datum::Int4))) {
            check_pair(TypeId::INT4, &a, &b);
        }

        #[test]
        fn int8s(a in nullable(any::<i64>().prop_map(Datum::Int8)), b in nullable(any::<i64>().prop_map(Datum::Int8))) {
            check_pair(TypeId::INT8, &a, &b);
        }

        #[test]
        fn floats(a in nullable(arb_f64().prop_map(Datum::Float8)), b in nullable(arb_f64().prop_map(Datum::Float8))) {
            check_pair(TypeId::FLOAT8, &a, &b);
        }

        #[test]
        fn numerics(
            ma in -100000i64..100000, sa in 0i64..6,
            mb in -100000i64..100000, sb in 0i64..6,
        ) {
            let mk = |m: i64, s: i64| Datum::Numeric(Numeric::from_decimal(BigDecimal::from(m).with_scale(s)));
            check_pair(TypeId::NUMERIC, &mk(ma, sa), &mk(mb, sb));
        }

        #[test]
        fn texts(
            a in prop::collection::vec(prop::sample::select(vec!['a', 'b', '\0', 'é', '\u{1F600}']), 0..5),
            b in prop::collection::vec(prop::sample::select(vec!['a', 'b', '\0', 'é', '\u{1F600}']), 0..5),
        ) {
            let a = Datum::Text(a.into_iter().collect());
            let b = Datum::Text(b.into_iter().collect());
            check_pair(TypeId::TEXT, &a, &b);
        }

        #[test]
        fn timestamps(a in any::<i64>(), b in any::<i64>()) {
            check_pair(TypeId::TIMESTAMP, &Datum::Timestamp(a), &Datum::Timestamp(b));
            check_pair(TypeId::TIMESTAMPTZ, &Datum::TimestampTz(a), &Datum::TimestampTz(b));
        }

        #[test]
        fn intervals(
            a in (-1000i32..1000, -1000i32..1000, -1_000_000_000_000i64..1_000_000_000_000),
            b in (-1000i32..1000, -1000i32..1000, -1_000_000_000_000i64..1_000_000_000_000),
        ) {
            check_pair(
                TypeId::INTERVAL,
                &Datum::Interval(Interval::new(a.0, a.1, a.2)),
                &Datum::Interval(Interval::new(b.0, b.1, b.2)),
            );
        }

        #[test]
        fn int_arrays(
            a in prop::collection::vec(prop::option::of(-3i32..3), 0..4),
            b in prop::collection::vec(prop::option::of(-3i32..3), 0..4),
        ) {
            let mk = |v: Vec<Option<i32>>| {
                Datum::array(Array::from_vec(
                    oids::INT4,
                    v.into_iter().map(|x| x.map(Datum::Int4).unwrap_or(Datum::Null)).collect(),
                ))
            };
            check_pair(TypeId::INT4_ARRAY, &mk(a), &mk(b));
        }
    }
}
