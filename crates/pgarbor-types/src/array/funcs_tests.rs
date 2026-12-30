use super::*;
use crate::context::{EnumLabel, IoConfig, TestSession};
use crate::registry::builtin_env;

fn ints(v: &[i32]) -> Datum {
    Datum::array(Array::from_vec(oids::INT4, v.iter().map(|x| Datum::Int4(*x)).collect()))
}

fn texts(v: &[Option<&str>]) -> Datum {
    let items = v
        .iter()
        .map(|x| match x {
            Some(s) => Datum::Text((*s).to_string()),
            None => Datum::Null,
        })
        .collect();
    Datum::array(Array::from_vec(oids::TEXT, items))
}

fn run<R>(arg_types: &[TypeId], f: impl FnOnce(&FuncCtx) -> R) -> R {
    let cfg = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types,
        result_type: TypeId::of(oids::TEXT),
        collation: 0,
    };
    f(&ctx)
}

#[test]
fn append_and_prepend() {
    let r = run(&[TypeId::of(oids::INT4_ARRAY), TypeId::INT4], |c| {
        array_append_fn(&[ints(&[1]), Datum::Int4(2)], c)
    });
    assert_eq!(r.unwrap(), ints(&[1, 2]));
    let r = run(&[TypeId::INT4, TypeId::of(oids::INT4_ARRAY)], |c| {
        array_prepend_fn(&[Datum::Int4(0), ints(&[1])], c)
    });
    assert_eq!(r.unwrap(), ints(&[0, 1]));
}

#[test]
fn dims_and_lengths() {
    let arr = Datum::array(Array { elem: oids::INT4, dims: vec![(2, 2)], items: vec![Datum::Int4(5), Datum::Int4(6)] });
    let r = run(&[], |c| array_dims_fn(std::slice::from_ref(&arr), c));
    assert_eq!(r.unwrap(), Datum::Text("[2:3]".to_string()));
    let r = run(&[], |c| array_cardinality_fn(std::slice::from_ref(&arr), c));
    assert_eq!(r.unwrap(), Datum::Int4(2));
}

#[test]
fn position_and_remove() {
    let r = run(&[], |c| array_position_fn(&[texts(&[Some("a"), Some("b")]), Datum::Text("b".into())], c));
    assert_eq!(r.unwrap(), Datum::Int4(2));
    let r = run(&[], |c| array_remove_fn(&[ints(&[1, 2, 1]), Datum::Int4(1)], c));
    assert_eq!(r.unwrap(), ints(&[2]));
}

#[test]
fn null_equality_and_ordering() {
    let with_null = Datum::array(Array {
        elem: oids::INT4,
        dims: vec![(2, 1)],
        items: vec![Datum::Int4(1), Datum::Null],
    });
    let r = run(&[], |c| array_eq_fn(&[with_null.clone(), with_null.clone()], c));
    assert_eq!(r.unwrap(), Datum::Bool(true));
    let r = run(&[], |c| array_lt_fn(&[ints(&[1, 2]), ints(&[1, 2, 0])], c));
    assert_eq!(r.unwrap(), Datum::Bool(true));
}

#[test]
fn containment() {
    let r = run(&[], |c| arraycontains_fn(&[texts(&[Some("a")]), texts(&[Some("a"), Some("a")])], c));
    assert_eq!(r.unwrap(), Datum::Bool(true));
}

#[test]
fn text_conversions() {
    let r = run(&[], |c| text_to_array_fn(&[Datum::Text("a,b,,c".into()), Datum::Text(",".into())], c));
    assert_eq!(r.unwrap(), texts(&[Some("a"), Some("b"), Some(""), Some("c")]));
    let nulls = Datum::array(Array {
        elem: oids::INT4,
        dims: vec![(3, 1)],
        items: vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)],
    });
    let r = run(&[], |c| {
        array_to_text_fn(&[nulls.clone(), Datum::Text(",".into()), Datum::Text("*".into())], c)
    });
    assert_eq!(r.unwrap(), Datum::Text("1,*,3".to_string()));
}

#[test]
fn unnest_and_trim() {
    let two_d = Datum::array(Array {
        elem: oids::INT4,
        dims: vec![(2, 1), (2, 1)],
        items: vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3), Datum::Int4(4)],
    });
    let n = run(&[], |c| array_unnest_fn(std::slice::from_ref(&two_d), c).map(|it| it.count()));
    assert_eq!(n.unwrap(), 4);
    let r = run(&[], |c| trim_array_fn(&[ints(&[1, 2, 3, 4, 5, 6]), Datum::Int4(2)], c));
    assert_eq!(r.unwrap(), ints(&[1, 2, 3, 4]));
}

#[test]
fn width_bucket_counts_thresholds() {
    let r = run(&[], |c| width_bucket_array_fn(&[Datum::Int4(3), ints(&[1, 2, 4])], c));
    assert_eq!(r.unwrap(), Datum::Int4(2));
}

/// Expected values from PostgreSQL 18 for an enum whose `red`/`purple` pg_enum OIDs are 16386/16388,
/// under the label they had before and after `ALTER TYPE ... RENAME VALUE`.
#[test]
fn enum_array_hashes_match_postgres() {
    const COLOR: Oid = pgarbor_common::FIRST_NORMAL_OID;

    struct ColorEnv(&'static str);

    impl TypeEnv for ColorEnv {
        fn type_info(&self, _oid: Oid) -> Option<registry::TypeInfo> {
            None
        }
        fn type_by_name(&self, _schema: Option<&str>, _typname: &str) -> Option<Oid> {
            None
        }
        fn enum_labels(&self, oid: Oid) -> Option<std::sync::Arc<[EnumLabel]>> {
            (oid == COLOR).then(|| {
                vec![
                    EnumLabel { oid: 16386, label: "red".to_string(), sort_order: 1.0 },
                    EnumLabel { oid: 16388, label: self.0.to_string(), sort_order: 2.0 },
                ]
                .into()
            })
        }
    }

    for second in ["purple", "mauve"] {
        let env = ColorEnv(second);
        let cfg = IoConfig::default();
        let sess = TestSession::default();
        let ctx = FuncCtx {
            env: &env,
            io: &cfg,
            session: &sess,
            arg_types: &[],
            result_type: TypeId::INT4,
            collation: 0,
        };
        let mut items = vec![Datum::Text("red".into()), Datum::Text(second.into())];
        let plain = Datum::array(Array::from_vec(COLOR, items.clone()));
        items.push(Datum::Null);
        let with_null = Datum::array(Array::from_vec(COLOR, items));
        assert_eq!(hash_array_fn(&[with_null], &ctx).unwrap(), Datum::Int4(995_438_408));
        assert_eq!(
            hash_array_extended_fn(&[plain, Datum::Int8(7)], &ctx).unwrap(),
            Datum::Int8(6_922_519_457_807_929_278)
        );
    }
}

#[test]
fn hash_array_int4_matches_pg187_oracle() {
    run(&[TypeId::of(oids::INT4_ARRAY)], |ctx| {
        let cases = [
            (ints(&[1, 2]), -2_087_800_271),
            (ints(&[1, 3]), 1_044_587_730),
            (ints(&[1, 4]), 61_604_966),
        ];
        for (arr, want) in cases {
            assert_eq!(hash_array_fn(&[arr], ctx).unwrap(), Datum::Int4(want));
        }
    });
}
