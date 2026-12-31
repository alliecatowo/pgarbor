use super::*;

fn builtin_env() -> crate::env::CatalogEnv {
    let snapshot = crate::snapshot::CatalogSnapshot::builtin_only().expect("builtin catalog");
    crate::env::CatalogEnv::with_default_path(snapshot)
}

#[test]
fn reloption_integers_accept_parse_int_spellings() {
    for (text, value) in [("0x46", 70), ("70.4", 70), ("70.5", 70), ("0106", 70), (" 7e1 ", 70), ("-1", -1), ("0", 0)] {
        assert_eq!(parse_reloption_int(text), Some(value), "{text}");
    }
    for text in ["", "abc", "08", "0x", "--1", "1k", "nan", "3000000000"] {
        assert_eq!(parse_reloption_int(text), None, "{text}");
    }
}

#[test]
fn rules_cover_only_implemented_classes() {
    let env = builtin_env();
    // record_image_ops compares bytes: a unique index on it must not merge 1.0 and 1.00 (aggregates).
    assert_eq!(key_rule(&env, 10036), Some(KeyRule::Compared));
    assert_eq!(key_rule(&env, 10064), Some(KeyRule::GinArray));
    assert_eq!(key_rule(&env, 10090), Some(KeyRule::GinJsonb));
    assert_eq!(key_rule(&env, 10091), Some(KeyRule::GinJsonbPath));
    assert_eq!(key_rule(&env, 10073), Some(KeyRule::TsVector));
    assert_eq!(key_rule(&env, 10072), Some(KeyRule::TsVector));
    assert!(KeyRule::TsVector.answers(1));
    assert!(KeyRule::TsVector.answers(2));
    assert_eq!(search_strategy(&env, 10073, 3636), Some(1)); // tsvector @@ tsquery
    for row in builtin_opclass_rows() {
        let rule = key_rule(&env, row.oid);
        match row.method {
            403 if row.name == "record_image_ops" => assert_eq!(rule, Some(KeyRule::Compared)),
            403 => assert_eq!(rule, Some(KeyRule::Ordered)),
            405 => assert_eq!(rule, Some(KeyRule::Hash)),
            783 if row.name == "tsvector_ops" => assert_eq!(rule, Some(KeyRule::TsVector)),
            783 | 4000 => assert_eq!(rule, Some(KeyRule::Scan)),
            3580 if row.name.contains("bloom") => assert_eq!(rule, Some(KeyRule::Bloom), "{}", row.name),
            3580 if row.name.contains("multi") => assert_eq!(rule, Some(KeyRule::MinMaxMulti), "{}", row.name),
            3580 if row.name.contains("inclusion") => assert_eq!(rule, Some(KeyRule::Scan), "{}", row.name),
            3580 => assert_eq!(rule, Some(KeyRule::MinMax), "{}", row.name),
            _ => {}
        }
    }
}

#[test]
fn strategies_come_from_the_operator_family() {
    let env = builtin_env();
    assert_eq!(search_strategy(&env, 10064, 2751), Some(2)); // anyarray @> anyarray
    assert_eq!(search_strategy(&env, 10090, 3246), Some(7)); // jsonb @> jsonb
    assert_eq!(search_strategy(&env, 10064, 96), None); // int4 = int4
}

#[test]
fn options_are_checked_per_method() {
    let one = |m, s: &str| validate_options(m, &[s.to_string()]);
    assert_eq!(one(IndexMethod::Hash, "fillfactor=60").ok(), Some(vec!["fillfactor=60".to_string()]));
    let err = one(IndexMethod::Hash, "fillfactor").err().expect("no value");
    assert_eq!(err.message, "invalid value for integer option \"fillfactor\": true");
    let err = one(IndexMethod::Gin, "gin_pending_list_limit=63").err().expect("bound");
    assert_eq!(err.message, "value 63 out of bounds for option \"gin_pending_list_limit\"");
    assert_eq!(err.detail.as_deref(), Some("Valid values are between \"64\" and \"2147483647\"."));
    let err = one(IndexMethod::Gin, "fillfactor=50").err().expect("unknown");
    assert_eq!(err.message, "unrecognized parameter \"fillfactor\"");
    assert_eq!(one(IndexMethod::Brin, "autosummarize").ok(), Some(vec!["autosummarize=true".to_string()]));
    let err = one(IndexMethod::Gist, "buffering=foo").err().expect("enum");
    assert_eq!(err.message, "invalid value for enum option \"buffering\": foo");
    assert_eq!(int_option(&["pages_per_range=4".to_string()], "pages_per_range", 128), 4);
}

#[test]
fn vector_options_validate_bounds_and_ef_m_ratio() {
    let hnsw = |opts: &[&str]| {
        validate_vector_options(VectorAm::Hnsw, &opts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    };
    let ivf = |opts: &[&str]| {
        validate_vector_options(VectorAm::Ivfflat, &opts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    };
    assert_eq!(hnsw(&["m=8", "ef_construction=32"]).unwrap(), vec!["m=8", "ef_construction=32"]);
    assert_eq!(hnsw(&["m=2", "ef_construction=4"]).unwrap(), vec!["m=2", "ef_construction=4"]);
    assert_eq!(hnsw(&["m=1"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(hnsw(&["m=101", "ef_construction=300"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(hnsw(&["ef_construction=3"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(hnsw(&["ef_construction=1001"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    let ratio = hnsw(&["m=20", "ef_construction=32"]).unwrap_err();
    assert_eq!(ratio.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(ratio.message, "ef_construction must be greater than or equal to 2 * m");
    assert_eq!(hnsw(&["m=40"]).unwrap_err().message, "ef_construction must be greater than or equal to 2 * m");
    assert_eq!(hnsw(&["lists=4"]).unwrap_err().message, "unrecognized parameter \"lists\"");
    assert_eq!(ivf(&["lists=4"]).unwrap(), vec!["lists=4"]);
    assert_eq!(ivf(&["lists=0"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(ivf(&["lists=32769"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(ivf(&["m=16"]).unwrap_err().message, "unrecognized parameter \"m\"");
}

#[test]
fn sql_language_handler_cannot_spoof_index_am() {
    let mut data = crate::data::CatalogData::default();
    data.insert(crate::model::CatalogObject::Namespace(crate::model::Namespace { oid: 2200, name: "public".into(), owner: 10, acl: None }));
    for (oid, name, body, language, probin) in [
        (50001, "fake_bt", "bthandler", builtin::LANG_SQL, None),
        (50002, "fake_bl", "blhandler", builtin::LANG_SQL, None),
        (50003, "fake_c_bt", "bthandler", builtin::LANG_C, Some("$libdir/tablefunc".into())),
        (50004, "fake_c_bl", "blhandler", builtin::LANG_C, Some("$libdir/tablefunc".into())),
    ] {
        data.insert(crate::model::CatalogObject::Function(crate::model::Function {
            probin, oid, name: name.into(), namespace: 2200, owner: 10,
            kind: crate::model::FuncKind::Function, language,
            args: Vec::new(), ret: 2278, retset: false,
            volatility: crate::model::FuncVolatility::Volatile,
            strict: false, security_definer: false, leakproof: false, parallel: b'u',
            cost: 100.0, rows: 0.0, body: body.into(), sql_body: None,
            extensions: Vec::new(), config: Vec::new(), acl: None,
            depends_on: Vec::new(), support: 0,
        }));
    }
    for (oid, name, handler) in [
        (50010, "spoof_bt", 50001), (50011, "spoof_bl", 50002),
        (50012, "spoof_c_bt", 50003), (50013, "spoof_c_bl", 50004),
    ] {
        data.ext.insert(oid, crate::model::ExtObject::AccessMethod(crate::model::AccessMethod {
            oid, name: name.into(), index: true, handler,
        }));
    }
    let snap = crate::snapshot::CatalogSnapshot::build(crate::persist::CatalogVersion::ZERO, data).unwrap();
    let env = crate::env::CatalogEnv::with_default_path(snap);
    assert_eq!(method_of(&env, 50010), None);
    assert!(!is_bloom_am(&env, 50011));
    assert_eq!(method_of(&env, 50012), None);
    assert!(!is_bloom_am(&env, 50013));
    assert_eq!(vector_am_of(&env, 50012), None);
}
