use super::*;
use crate::context::{IoConfig, TestSession};
use crate::registry;
use std::borrow::Cow;

/// A user enum `mood` with a sort order that differs from label text order.
const MOOD: Oid = pgarbor_common::FIRST_NORMAL_OID;

struct MoodEnv;

fn mood_labels() -> Arc<[EnumLabel]> {
    vec![
        EnumLabel { oid: 16385, label: "sad".to_string(), sort_order: 1.0 },
        EnumLabel { oid: 16386, label: "ok".to_string(), sort_order: 2.0 },
        EnumLabel { oid: 16387, label: "happy".to_string(), sort_order: 3.0 },
    ]
    .into()
}

impl TypeEnv for MoodEnv {
    fn type_info(&self, oid: Oid) -> Option<registry::TypeInfo> {
        if oid != MOOD {
            return registry::builtin_env().type_info(oid);
        }
        let mut info = registry::builtin_env().type_info(crate::oids::TEXT)?;
        info.oid = MOOD;
        info.name = Cow::Borrowed("mood");
        info.typtype = b'e';
        info.category = b'E';
        info.input = "enum_in";
        info.output = "enum_out";
        info.receive = "enum_recv";
        info.send = "enum_send";
        Some(info)
    }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        if typname == "mood" && matches!(schema, None | Some("public")) {
            return Some(MOOD);
        }
        registry::builtin_env().type_by_name(schema, typname)
    }
    fn enum_labels(&self, oid: Oid) -> Option<Arc<[EnumLabel]>> {
        (oid == MOOD).then(mood_labels)
    }
}

fn label(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

fn mood_array(items: &[&str]) -> Datum {
    label_array(MOOD, items.iter().copied())
}

#[test]
fn input_accepts_only_exact_labels() {
    let env = MoodEnv;
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(&env, &cfg);
    assert_eq!(input(&ctx, TypeId::of(MOOD), "ok").unwrap(), label("ok"));
    let err = input(&ctx, TypeId::of(MOOD), "meh").unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(err.message, "invalid input value for enum mood: \"meh\"");
    assert!(input(&ctx, TypeId::of(MOOD), "OK").is_err());
}

#[test]
fn output_and_binary_round_trip() {
    let env = MoodEnv;
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(&env, &cfg);
    assert_eq!(output(&ctx, TypeId::of(MOOD), &label("happy")).unwrap(), "happy");
    assert_eq!(send(&ctx, TypeId::of(MOOD), &label("happy")).unwrap(), b"happy".to_vec());
    assert_eq!(recv(&ctx, TypeId::of(MOOD), b"sad").unwrap(), label("sad"));
    assert!(recv(&ctx, TypeId::of(MOOD), b"nope").is_err());
    assert!(recv(&ctx, TypeId::of(MOOD), &[0xff]).is_err());
}

#[test]
fn ordering_uses_sort_order_not_text() {
    let env = MoodEnv;
    assert_eq!(cmp_labels(&env, MOOD, "happy", "sad").unwrap(), Ordering::Greater);
    assert_eq!(cmp_labels(&env, MOOD, "ok", "ok").unwrap(), Ordering::Equal);
    assert_eq!(label_sort_order(&env, MOOD, "ok").unwrap(), 2.0);
    assert!(cmp_labels(&env, MOOD, "ok", "meh").is_err());
}

#[test]
fn range_and_endpoint_functions() {
    let env = MoodEnv;
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let types = [TypeId::of(MOOD)];
    let ctx = FuncCtx {
        env: &env,
        io: &cfg,
        session: &sess,
        arg_types: &types,
        result_type: TypeId::of(MOOD),
        collation: 0,
    };
    let null = Datum::Null;

    assert_eq!(enum_range_all(std::slice::from_ref(&null), &ctx).unwrap(), mood_array(&["sad", "ok", "happy"]));
    assert_eq!(
        enum_range_bounds(&[label("ok"), null.clone()], &ctx).unwrap(),
        mood_array(&["ok", "happy"])
    );
    assert_eq!(enum_range_bounds(&[null.clone(), label("ok")], &ctx).unwrap(), mood_array(&["sad", "ok"]));
    assert_eq!(
        enum_range_bounds(&[label("ok"), label("ok")], &ctx).unwrap(),
        mood_array(&["ok"])
    );
    assert_eq!(enum_range_bounds(&[label("happy"), label("sad")], &ctx).unwrap(), mood_array(&[]));
    assert_eq!(enum_first(std::slice::from_ref(&null), &ctx).unwrap(), label("sad"));
    assert_eq!(enum_last(std::slice::from_ref(&null), &ctx).unwrap(), label("happy"));
}

#[test]
fn comparison_functions() {
    let env = MoodEnv;
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let types = [TypeId::of(MOOD), TypeId::of(MOOD)];
    let ctx = FuncCtx {
        env: &env,
        io: &cfg,
        session: &sess,
        arg_types: &types,
        result_type: TypeId::of(MOOD),
        collation: 0,
    };
    assert_eq!(enum_lt(&[label("sad"), label("happy")], &ctx).unwrap(), Datum::Bool(true));
    assert_eq!(enum_gt(&[label("sad"), label("happy")], &ctx).unwrap(), Datum::Bool(false));
    assert_eq!(enum_cmp(&[label("happy"), label("sad")], &ctx).unwrap(), Datum::Int4(1));
    assert_eq!(enum_smaller(&[label("happy"), label("sad")], &ctx).unwrap(), label("sad"));
    assert_eq!(enum_larger(&[label("happy"), label("sad")], &ctx).unwrap(), label("happy"));
    assert_eq!(enum_eq(&[label("ok"), label("ok")], &ctx).unwrap(), Datum::Bool(true));
    assert_eq!(enum_ne(&[label("ok"), label("sad")], &ctx).unwrap(), Datum::Bool(true));
}

/// `mood` after `ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'` (same pg_enum OID and sort order),
/// plus a domain `mood_d` over it.
struct RenamedMoodEnv;

const MOOD_DOMAIN: Oid = MOOD + 1;

impl TypeEnv for RenamedMoodEnv {
    fn composite_fields(&self, ty: Oid) -> Option<Arc<[crate::context::CompositeField]>> {
        use crate::context::CompositeField;
        (ty == 4_000_000_002).then(|| vec![
            CompositeField { name: "gone".into(), type_id: TypeId::of(crate::oids::TEXT), dropped: true, collation: 0 },
            CompositeField { name: "m".into(), type_id: TypeId::of(MOOD), dropped: false, collation: 0 },
        ].into())
    }
    fn type_info(&self, oid: Oid) -> Option<registry::TypeInfo> {
        if oid == MOOD_DOMAIN {
            let mut info = MoodEnv.type_info(MOOD)?;
            info.oid = MOOD_DOMAIN;
            info.name = Cow::Borrowed("mood_d");
            info.typtype = b'd';
            info.basetype = MOOD;
            return Some(info);
        }
        MoodEnv.type_info(oid)
    }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        MoodEnv.type_by_name(schema, typname)
    }
    fn enum_labels(&self, oid: Oid) -> Option<Arc<[EnumLabel]>> {
        (oid == MOOD).then(|| {
            vec![
                EnumLabel { oid: 16385, label: "sad".to_string(), sort_order: 1.0 },
                EnumLabel { oid: 16386, label: "fine".to_string(), sort_order: 2.0 },
                EnumLabel { oid: 16387, label: "happy".to_string(), sort_order: 3.0 },
            ]
            .into()
        })
    }
}

#[test]
fn stored_value_reads_back_after_rename_value() {
    let env = RenamedMoodEnv;
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(&env, &cfg);
    let ty = TypeId::of(MOOD);

    // A row written before the rename holds the old label: reading it is the reported 22P03.
    let mut stored = label("ok");
    let err = output(&ctx, ty, &stored).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_BINARY_REPRESENTATION);

    // The rename rewrites the stored value; it then reads as the new label and keeps its position.
    assert!(rename_stored_label(&env, MOOD, MOOD, "ok", "fine", &mut stored).unwrap());
    assert_eq!(output(&ctx, ty, &stored).unwrap(), "fine");
    assert_eq!(cmp_labels(&env, MOOD, label_of(&stored).unwrap(), "sad").unwrap(), Ordering::Greater);
    assert_eq!(cmp_labels(&env, MOOD, label_of(&stored).unwrap(), "happy").unwrap(), Ordering::Less);

    // Other labels and NULL are untouched.
    let mut other = label("sad");
    assert!(!rename_stored_label(&env, MOOD, MOOD, "ok", "fine", &mut other).unwrap());
    assert_eq!(other, label("sad"));
    let mut null = Datum::Null;
    assert!(!rename_stored_label(&env, MOOD, MOOD, "ok", "fine", &mut null).unwrap());

    // Invalid input still fails after the rename: the old name and unknown names are 22P02.
    for bad in ["ok", "meh", "FINE"] {
        let err = input(&ctx, ty, bad).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(err.message, format!("invalid input value for enum mood: \"{bad}\""));
    }
    assert_eq!(input(&ctx, ty, "fine").unwrap(), label("fine"));
}

#[test]
fn rename_stored_label_follows_domains_arrays_and_records() {
    let env = RenamedMoodEnv;

    let mut via_domain = label("ok");
    assert!(rename_stored_label(&env, MOOD_DOMAIN, MOOD, "ok", "fine", &mut via_domain).unwrap());
    assert_eq!(via_domain, label("fine"));

    // An array whose type is unknown to the env falls back to the array's element OID.
    let mut arr = mood_array(&["ok", "sad", "ok"]);
    assert!(rename_stored_label(&env, 4_000_000_000, MOOD, "ok", "fine", &mut arr).unwrap());
    assert_eq!(arr, mood_array(&["fine", "sad", "fine"]));

    // Plain text that happens to equal the old label is not an enum value.
    let mut text = label("ok");
    assert!(!rename_stored_label(&env, crate::oids::TEXT, MOOD, "ok", "fine", &mut text).unwrap());
    assert_eq!(text, label("ok"));

    let mut rec = Datum::record(vec![label("ok")]);
    assert!(rename_stored_label(&env, 4_000_000_001, MOOD, "ok", "fine", &mut rec).is_err());
    assert_eq!(rec, Datum::record(vec![label("ok")]));
    for mut values in [vec![label("ok")], vec![Datum::Null, label("ok")]] {
        let mut rec = Datum::record(values.clone());
        assert!(rename_stored_label(&env, 4_000_000_002, MOOD, "ok", "fine", &mut rec).unwrap());
        *values.last_mut().unwrap() = label("fine");
        assert_eq!(rec, Datum::record(values));
    }
    let mut invalid = Datum::record(vec![]);
    assert!(rename_stored_label(&env, 4_000_000_002, MOOD, "ok", "fine", &mut invalid).is_err());
}

#[test]
fn lookup_covers_owned_procs() {
    let names = [
        "enum_eq", "enum_ne", "enum_lt", "enum_le", "enum_gt", "enum_ge", "enum_cmp", "enum_smaller",
        "enum_larger", "enum_first", "enum_last", "enum_range_bounds", "enum_range_all", "hashenum",
        "hashenumextended",
    ];
    for p in crate::catalog_data::PROCS.iter().filter(|p| p.module == crate::catalog_data::ImplModule::Enum) {
        assert!(names.contains(&p.prosrc), "unexpected enum proc {}", p.prosrc);
        assert!(lookup(p).is_some(), "no implementation for {}", p.prosrc);
    }
}
