use super::*;
use crate::context::{IoConfig, TestSession};
use crate::registry;

const SAMPLE: [u8; 16] = [
    0xa0, 0xee, 0xbc, 0x99, 0x9c, 0x0b, 0x4e, 0xf8, 0xbb, 0x6d, 0x6b, 0xb9, 0xbd, 0x38, 0x0a, 0x11,
];

fn uuid_of(d: Datum) -> [u8; 16] {
    match d {
        Datum::Uuid(u) => u,
        other => panic!("expected uuid, got {other:?}"),
    }
}

#[test]
fn parse_accepted_forms() {
    assert_eq!(parse_uuid("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11").unwrap(), SAMPLE);
    assert_eq!(parse_uuid("A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11").unwrap(), SAMPLE);
    assert_eq!(parse_uuid("{A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11}").unwrap(), SAMPLE);
    assert_eq!(parse_uuid("a0ee-bc99-9c0b-4ef8-bb6d-6bb9-bd38-0a11").unwrap(), SAMPLE);
    assert_eq!(parse_uuid("a0eebc99-9c0b4ef8-bb6d-6bb9bd380a11").unwrap(), SAMPLE);
    assert_eq!(parse_uuid("a0eebc999c0b4ef8bb6d6bb9bd380a11").unwrap(), SAMPLE);
}

#[test]
fn parse_rejected_forms() {
    for bad in [
        "a0eebc999c0b4ef8bb6d6bb9bd380a1",
        "{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
        "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}",
        "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11-",
        "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11 ",
        " a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
        "g0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
        "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1",
        "",
    ] {
        let e = parse_uuid(bad).unwrap_err();
        assert_eq!(e.sqlstate.code(), "22P02", "input {bad:?}");
        assert_eq!(e.message, format!("invalid input syntax for type uuid: \"{bad}\""));
    }
}

#[test]
fn text_roundtrip() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    let d = input(&ctx, TypeId::UUID, "{A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11}").unwrap();
    assert_eq!(output(&ctx, TypeId::UUID, &d).unwrap(), "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
}

#[test]
fn binary_io() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    let d = Datum::Uuid(SAMPLE);
    let bytes = send(&ctx, TypeId::UUID, &d).unwrap();
    assert_eq!(bytes, SAMPLE.to_vec());
    assert_eq!(recv(&ctx, TypeId::UUID, &bytes).unwrap(), d);
    let e = recv(&ctx, TypeId::UUID, &bytes[..15]).unwrap_err();
    assert_eq!(e.sqlstate.code(), "08P01");
}

#[test]
fn gen_random_uuid_v4_bits() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    for _ in 0..16 {
        let u = uuid_of(gen_random_uuid(&[], &ctx).unwrap());
        assert_eq!(u[6] >> 4, 4);
        assert_eq!(u[8] & 0xc0, 0x80);
    }
}

#[test]
fn uuidv7_version_and_order() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let mut prev: Option<[u8; 16]> = None;
    for _ in 0..50 {
        let u = uuid_of(uuidv7(&[], &ctx).unwrap());
        assert_eq!(u[6] >> 4, 7);
        assert_eq!(u[8] & 0xc0, 0x80);
        if let Some(p) = prev {
            assert!(p[..8] <= u[..8], "uuidv7 moved backwards");
        }
        prev = Some(u);
        let v = uuid_of(Datum::Uuid(u));
        let version = uuid_extract_version(&[Datum::Uuid(v)], &ctx).unwrap();
        assert_eq!(version, Datum::Int2(7));
    }
}

#[test]
fn uuidv7_timestamp_from_session_clock() {
    let sess = TestSession { now: 0, ..TestSession::default() };
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let u = uuid_of(uuidv7(&[], &ctx).unwrap());
    match uuid_extract_timestamp(&[Datum::Uuid(u)], &ctx).unwrap() {
        // Session clock 0 is 2000-01-01; the UUID carries that millisecond (plus a tiny step).
        Datum::TimestampTz(ts) => assert!((0..1_000_000).contains(&ts), "ts {ts}"),
        other => panic!("expected timestamptz, got {other:?}"),
    }
}

#[test]
fn uuidv7_interval_infinite_rejected() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let e = uuidv7_interval(&[Datum::Interval(Interval::INFINITY)], &ctx).unwrap_err();
    assert_eq!(e.sqlstate.code(), "22008");
}

#[test]
fn uuidv7_interval_shifts_by_a_day() {
    let sess = TestSession { now: 0, ..TestSession::default() };
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let ns = PG_UNIX_EPOCH_OFFSET_US * NS_PER_US;
    let u = uuid_of(shift_uuidv7(&ctx, ns, Interval::new(0, 1, 0)).unwrap());
    match uuid_extract_timestamp(&[Datum::Uuid(u)], &ctx).unwrap() {
        Datum::TimestampTz(ts) => assert_eq!(ts, 86_400_000_000),
        other => panic!("expected timestamptz, got {other:?}"),
    }
}

#[test]
fn uuidv7_shift_in_named_zone() {
    let sess = TestSession::default();
    let cfg = IoConfig {
        time_zone: crate::context::TimeZoneSetting::Named("America/New_York".into()),
        ..IoConfig::default()
    };
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[TypeId::INTERVAL],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let shifted = crate::func::call(6430, &[Datum::Interval(Interval::new(0, 0, 3_600_000_000))], &ctx);
    assert!(matches!(shifted.unwrap(), Datum::Uuid(_)));
    assert_eq!(crate::func::call(6430, &[Datum::Null], &ctx).unwrap(), Datum::Null);
    let by_day = crate::func::call(6430, &[Datum::Interval(Interval::new(0, 1, 0))], &ctx);
    assert!(matches!(by_day.unwrap(), Datum::Uuid(_)));
}

#[test]
fn uuidv7_interval_timestamp_boundaries() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[TypeId::INTERVAL],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let ns = PG_UNIX_EPOCH_OFFSET_US * NS_PER_US;
    for ts in [UUIDV7_MIN_TIMESTAMP, UUIDV7_MAX_TIMESTAMP] {
        let uuid = shift_uuidv7(&ctx, ns, Interval::new(0, 0, ts)).unwrap();
        assert_eq!(uuid_extract_timestamp(&[uuid], &ctx).unwrap(), Datum::TimestampTz(ts));
    }
    for ts in [UUIDV7_MIN_TIMESTAMP - 1, UUIDV7_MAX_TIMESTAMP + 1] {
        let err = shift_uuidv7(&ctx, ns, Interval::new(0, 0, ts)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22008");
        assert_eq!(err.message, "timestamp out of range for UUID version 7");
    }
}

#[test]
fn extract_version_and_timestamp_null_cases() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    // SAMPLE has variant bits 10 and version 4: version is 4, no timestamp.
    assert_eq!(uuid_extract_version(&[Datum::Uuid(SAMPLE)], &ctx).unwrap(), Datum::Int2(4));
    assert_eq!(uuid_extract_timestamp(&[Datum::Uuid(SAMPLE)], &ctx).unwrap(), Datum::Null);
    // Non-RFC variant (byte 8 top bits not 10) is NULL for both.
    let mut nonrfc = SAMPLE;
    nonrfc[8] = 0x00;
    assert_eq!(uuid_extract_version(&[Datum::Uuid(nonrfc)], &ctx).unwrap(), Datum::Null);
    assert_eq!(uuid_extract_timestamp(&[Datum::Uuid(nonrfc)], &ctx).unwrap(), Datum::Null);
}

#[test]
fn extract_timestamp_v1() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    // Version 1 UUID whose 100 ns count is the Unix epoch (0x01B21DD213814000) plus 946684800 s,
    // i.e. exactly 2000-01-01 00:00:00 UTC, which is PostgreSQL timestamp 0.
    let u: [u8; 16] = [
        0x63, 0xb0, 0x00, 0x00, 0xbf, 0xde, 0x11, 0xd3, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    assert_eq!(uuid_extract_version(&[Datum::Uuid(u)], &ctx).unwrap(), Datum::Int2(1));
    assert_eq!(uuid_extract_timestamp(&[Datum::Uuid(u)], &ctx).unwrap(), Datum::TimestampTz(0));
}

#[test]
fn comparisons_are_memcmp_order() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let mut hi = SAMPLE;
    hi[0] = 0xff;
    let args = [Datum::Uuid(SAMPLE), Datum::Uuid(hi)];
    assert_eq!(uuid_lt(&args, &ctx).unwrap(), Datum::Bool(true));
    assert_eq!(uuid_gt(&args, &ctx).unwrap(), Datum::Bool(false));
    assert_eq!(uuid_eq(&args, &ctx).unwrap(), Datum::Bool(false));
    assert_eq!(uuid_ne(&args, &ctx).unwrap(), Datum::Bool(true));
    assert_eq!(uuid_le(&args, &ctx).unwrap(), Datum::Bool(true));
    assert_eq!(uuid_ge(&args, &ctx).unwrap(), Datum::Bool(false));
    assert_eq!(uuid_cmp(&args, &ctx).unwrap(), Datum::Int4(-1));
    let same = [Datum::Uuid(SAMPLE), Datum::Uuid(SAMPLE)];
    assert_eq!(uuid_cmp(&same, &ctx).unwrap(), Datum::Int4(0));
    assert_eq!(uuid_eq(&same, &ctx).unwrap(), Datum::Bool(true));
}

#[test]
fn hash_procs_run() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::UUID,
        collation: 0,
    };
    let a = uuid_hash(&[Datum::Uuid(SAMPLE)], &ctx).unwrap();
    let b = uuid_hash(&[Datum::Uuid(SAMPLE)], &ctx).unwrap();
    assert_eq!(a, b);
    assert!(matches!(uuid_hash_extended(&[Datum::Uuid(SAMPLE), Datum::Int8(0)], &ctx).unwrap(), Datum::Int8(_)));
}

#[test]
fn registry_resolves_uuid_procs() {
    // uuidv4 (6428) and gen_random_uuid (3432) share the C symbol; uuidv7 0-arg is 6429.
    for oid in [2956u32, 2960, 3432, 6428, 6429, 6430, 6343, 6342] {
        assert!(crate::func::implementation(oid).is_ok(), "oid {oid}");
    }
}
