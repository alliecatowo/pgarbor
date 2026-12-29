//! PG `outDatum`: the bytes a constant has in PostgreSQL's memory (little-endian, 64-bit).
use pgarbor_common::Oid;
use pgarbor_types::json::Jsonb;
use pgarbor_types::numeric::{io::format_numeric, Numeric};
use pgarbor_types::{oids, Datum, TypeEnv};

fn varlena(payload: &[u8]) -> Option<Vec<u8>> {
    let total = u32::try_from(payload.len().checked_add(4)?).ok().filter(|n| *n < 1 << 30)?;
    let mut out = (total << 2).to_le_bytes().to_vec();
    out.extend_from_slice(payload);
    Some(out)
}

fn pad(out: &mut Vec<u8>, align: usize) {
    while !out.len().is_multiple_of(align) {
        out.push(0);
    }
}

/// The on-disk `NumericData`, varlena header included.
fn numeric(n: &Numeric) -> Option<Vec<u8>> {
    let special = match n {
        Numeric::NaN => Some(0xC000u16),
        Numeric::PosInf => Some(0xD000),
        Numeric::NegInf => Some(0xF000),
        Numeric::Finite(_) => None,
    };
    if let Some(header) = special {
        return varlena(&header.to_le_bytes());
    }
    let text = format_numeric(n).ok()?;
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.as_str()),
    };
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let dscale = u16::try_from(frac.len()).ok()?;
    // Base 10000 digits, aligned on the decimal point.
    let int = format!("{}{int}", "0".repeat((4 - int.len() % 4) % 4));
    let frac = format!("{frac}{}", "0".repeat((4 - frac.len() % 4) % 4));
    let mut digits: Vec<u16> = Vec::new();
    for chunk in int.as_bytes().chunks(4).chain(frac.as_bytes().chunks(4)) {
        digits.push(std::str::from_utf8(chunk).ok()?.parse().ok()?);
    }
    let mut weight = i64::try_from(int.len() / 4).ok()? - 1;
    let leading = digits.iter().take_while(|d| **d == 0).count();
    digits.drain(..leading);
    weight -= i64::try_from(leading).ok()?;
    while digits.last() == Some(&0) {
        digits.pop();
    }
    if digits.is_empty() {
        weight = 0;
    }
    let negative = negative && !digits.is_empty();
    let mut payload = Vec::new();
    if dscale <= 63 && (-64..=63).contains(&weight) {
        let mut header = 0x8000u16 | (dscale << 7) | (weight as u16 & 0x3F);
        if negative {
            header |= 0x2000;
        }
        if weight < 0 {
            header |= 0x40;
        }
        payload.extend_from_slice(&header.to_le_bytes());
    } else {
        let sign: u16 = if negative { 0x4000 } else { 0 };
        payload.extend_from_slice(&(sign | (dscale & 0x3FFF)).to_le_bytes());
        payload.extend_from_slice(&i16::try_from(weight).ok()?.to_le_bytes());
    }
    for d in digits {
        payload.extend_from_slice(&d.to_le_bytes());
    }
    varlena(&payload)
}

const JB_STRING: u32 = 0;
const JB_NUMERIC: u32 = 0x1000_0000;
const JB_FALSE: u32 = 0x2000_0000;
const JB_TRUE: u32 = 0x3000_0000;
const JB_NULL: u32 = 0x4000_0000;
const JB_CONTAINER: u32 = 0x5000_0000;

/// PG `convertJsonbArray`/`convertJsonbObject` appended to `out`; `flags` is the container header's.
fn container(out: &mut Vec<u8>, flags: u32, keys: &[&str], values: &[&Jsonb]) -> Option<()> {
    let count = u32::try_from(values.len()).ok()?;
    out.extend_from_slice(&(count | flags).to_le_bytes());
    let entries = out.len();
    out.resize(entries + (keys.len() + values.len()) * 4, 0);
    let data = out.len();
    let mut index = 0usize;
    let mut put = |out: &mut Vec<u8>, kind: u32, start: usize| -> Option<()> {
        let len = u32::try_from(out.len() - start).ok()?;
        let entry = if index.is_multiple_of(32) {
            kind | u32::try_from(out.len() - data).ok()? | 0x8000_0000
        } else {
            kind | len
        };
        out.get_mut(entries + index * 4..entries + index * 4 + 4)?.copy_from_slice(&entry.to_le_bytes());
        index += 1;
        Some(())
    };
    for key in keys {
        let start = out.len();
        out.extend_from_slice(key.as_bytes());
        put(out, JB_STRING, start)?;
    }
    for value in values {
        let start = out.len();
        let kind = match value {
            Jsonb::Null => JB_NULL,
            Jsonb::Bool(false) => JB_FALSE,
            Jsonb::Bool(true) => JB_TRUE,
            Jsonb::String(s) => {
                out.extend_from_slice(s.as_bytes());
                JB_STRING
            }
            Jsonb::Number(n) => {
                pad(out, 4);
                out.extend(numeric(n)?);
                JB_NUMERIC
            }
            Jsonb::Array(_) | Jsonb::Object(_) => {
                pad(out, 4);
                jsonb_container(out, value)?;
                JB_CONTAINER
            }
        };
        put(out, kind, start)?;
    }
    Some(())
}

fn jsonb_container(out: &mut Vec<u8>, value: &Jsonb) -> Option<()> {
    match value {
        Jsonb::Array(items) => container(out, 0x4000_0000, &[], &items.iter().collect::<Vec<_>>()),
        Jsonb::Object(pairs) => {
            let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
            container(out, 0x2000_0000, &keys, &pairs.iter().map(|(_, v)| v).collect::<Vec<_>>())
        }
        scalar => container(out, 0x5000_0000, &[], &[scalar]),
    }
}

/// The bytes of a non-null `value` of type `ty`; `None` for a type this does not write yet.
pub(super) fn image(env: &dyn TypeEnv, ty: Oid, value: &Datum) -> Option<Vec<u8>> {
    let info = env.type_info(ty)?;
    if info.typtype == b'd' {
        return image(env, info.basetype, value);
    }
    // By-value types fill a whole Datum: signed ones are sign-extended.
    let word = |v: i64| Some(v.to_le_bytes().to_vec());
    match value {
        Datum::Bool(v) => word(i64::from(*v)),
        Datum::Int2(v) => word(i64::from(*v)),
        Datum::Int4(v) => word(i64::from(*v)),
        Datum::Int8(v) => word(*v),
        Datum::Float4(v) => word(i64::from(v.to_bits() as i32)),
        Datum::Float8(v) => word(v.to_bits() as i64),
        Datum::Oid(v) => word(i64::from(*v)),
        Datum::Char(v) => word(i64::from(*v)),
        Datum::Date(v) => word(i64::from(*v)),
        Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => word(*v),
        Datum::TimeTz(time, zone) => {
            let mut out = time.to_le_bytes().to_vec();
            out.extend_from_slice(&zone.to_le_bytes());
            Some(out)
        }
        Datum::Interval(v) => {
            let mut out = v.micros.to_le_bytes().to_vec();
            out.extend_from_slice(&v.days.to_le_bytes());
            out.extend_from_slice(&v.months.to_le_bytes());
            Some(out)
        }
        Datum::Uuid(v) => Some(v.to_vec()),
        Datum::MacAddr(v) => Some(v.to_vec()),
        Datum::MacAddr8(v) => Some(v.to_vec()),
        Datum::Text(s) => match info.len {
            -1 => varlena(s.as_bytes()),
            -2 => Some([s.as_bytes(), &[0]].concat()),
            n => {
                let mut out = s.as_bytes().to_vec();
                out.resize(usize::try_from(n).ok()?, 0);
                Some(out)
            }
        },
        Datum::Json(s) => varlena(s.as_bytes()),
        Datum::Bytea(b) => varlena(b),
        Datum::Numeric(n) => numeric(n),
        Datum::Jsonb(j) => {
            let mut out = Vec::new();
            jsonb_container(&mut out, j)?;
            varlena(&out)
        }
        Datum::Array(a) => {
            let element = env.type_info(a.elem)?;
            let align = match element.align {
                b'd' => 8,
                b'i' => 4,
                b's' => 2,
                _ => 1,
            };
            let ndim = if a.items.is_empty() { 0 } else { a.dims.len() };
            let nulls = a.items.iter().any(|i| matches!(i, Datum::Null));
            let bitmap = if nulls { a.items.len().div_ceil(8) } else { 0 };
            let start = (16 + 8 * ndim + bitmap).div_ceil(8) * 8;
            // Offsets count the four bytes of the length word in front.
            let mut out = vec![0u8; 4];
            out.extend_from_slice(&i32::try_from(ndim).ok()?.to_le_bytes());
            out.extend_from_slice(&(if nulls { i32::try_from(start).ok()? } else { 0 }).to_le_bytes());
            out.extend_from_slice(&a.elem.to_le_bytes());
            for (length, _) in a.dims.iter().take(ndim) {
                out.extend_from_slice(&length.to_le_bytes());
            }
            for (_, lower) in a.dims.iter().take(ndim) {
                out.extend_from_slice(&lower.to_le_bytes());
            }
            if nulls {
                let at = out.len();
                out.resize(at + bitmap, 0);
                for (i, item) in a.items.iter().enumerate() {
                    if !matches!(item, Datum::Null) {
                        *out.get_mut(at + i / 8)? |= 1 << (i % 8);
                    }
                }
            }
            if ndim > 0 {
                pad(&mut out, 8);
            }
            for item in a.items.iter().filter(|i| !matches!(i, Datum::Null)) {
                let mut bytes = image(env, a.elem, item)?;
                if element.len > 0 {
                    bytes.truncate(usize::try_from(element.len).ok()?);
                }
                out.extend(bytes);
                pad(&mut out, align);
            }
            varlena(out.get(4..)?)
        }
        Datum::Range(r) => {
            let subtype = pgarbor_types::range::range_subtype_of(env, r.type_oid)?;
            let element = env.type_info(subtype)?;
            let mut out = vec![0u8; 4];
            out.extend_from_slice(&r.type_oid.to_le_bytes());
            let flags = match &r.bounds {
                None => 0x01u8,
                Some((lower, upper)) => {
                    let mut flags = 0;
                    for (bound, inclusive, infinite) in [(lower, 0x02, 0x08), (upper, 0x04, 0x10)] {
                        match &bound.value {
                            None => flags |= infinite,
                            Some(v) => {
                                if bound.inclusive {
                                    flags |= inclusive;
                                }
                                let align = match element.align {
                                    b'd' => 8,
                                    b'i' => 4,
                                    b's' => 2,
                                    _ => 1,
                                };
                                if element.len != -1 {
                                    pad(&mut out, align);
                                    out.extend(image(env, subtype, v)?.get(..usize::try_from(element.len).ok()?)?);
                                } else {
                                    // A short varlena needs no alignment.
                                    let full = image(env, subtype, v)?;
                                    let payload = full.get(4..)?;
                                    if payload.len() <= 126 {
                                        out.push((((payload.len() + 1) as u8) << 1) | 1);
                                        out.extend_from_slice(payload);
                                    } else {
                                        pad(&mut out, align);
                                        out.extend(full);
                                    }
                                }
                            }
                        }
                    }
                    flags
                }
            };
            out.push(flags);
            varlena(out.get(4..)?)
        }
        Datum::Bits(b) => {
            let mut out = i32::try_from(b.len()).ok()?.to_le_bytes().to_vec();
            out.extend_from_slice(b.bytes());
            varlena(&out)
        }
        Datum::Inet(n) => {
            let mut out = vec![if n.v6 { 3 } else { 2 }, n.bits];
            out.extend_from_slice(n.addr.get(..if n.v6 { 16 } else { 4 })?);
            varlena(&out)
        }
        Datum::Null | Datum::Record(_) | Datum::TsVector(_) | Datum::TsQuery(_) => None,
        Datum::Multirange(_) | Datum::Geo(_) => None,
    }
}

/// `outDatum` of the bytes: the length that counts and every byte as an unsigned number (PostgreSQL on
/// arm64, where `char` is unsigned; a by-value type shows the whole 8-byte Datum).
pub(super) fn write(out: &mut String, ty: Oid, len: i16, byval: bool, bytes: &[u8]) {
    let length = match (byval, len) {
        (true, n) => usize::from(n.unsigned_abs()),
        (false, _) => bytes.len(),
    };
    debug_assert!(ty != oids::UNKNOWN || !byval);
    out.push_str(&format!("{length} [ "));
    for b in bytes {
        out.push_str(&format!("{b} "));
    }
    out.push(']');
}

#[cfg(test)]
mod tests {
    use super::image;
    use pgarbor_types::range::{Range, RangeBound};
    use pgarbor_types::{oids, registry, Datum};

    #[test]
    fn char_datum_is_zero_extended_for_arm64() {
        let bytes = image(registry::builtin_env(), oids::CHAR, &Datum::Char(200)).expect("char image");
        assert_eq!(bytes, 200u64.to_le_bytes());
    }

    #[test]
    fn range_short_varlena_boundary_is_126_payload_bytes() {
        let env = registry::builtin_env();
        let make = |groups: usize| {
            let num = pgarbor_types::numeric::io::parse_numeric(&"1".repeat(groups * 4)).expect("numeric");
            let r = Range {
                type_oid: oids::NUMRANGE,
                bounds: Some((
                    RangeBound { value: Some(Datum::Numeric(num)), inclusive: true },
                    RangeBound { value: None, inclusive: false },
                )),
            };
            image(env, oids::NUMRANGE, &Datum::Range(Box::new(r))).expect("numrange image")
        };
        // 62 base-10000 digits with 2-byte short numeric header = 126 payload bytes -> 1-byte varlena header.
        // 4 (vl_len_) + 4 (rngtypid) + 1 (short hdr) + 126 (payload) + 1 (flags) = 136 bytes.
        assert_eq!(make(62).len(), 136);
        // 63 base-10000 digits = 128 payload bytes -> 4-byte varlena header.
        // 4 (vl_len_) + 4 (rngtypid) + 4 (full hdr) + 128 (payload) + 1 (flags) = 141 bytes.
        assert_eq!(make(63).len(), 141);
    }
}
