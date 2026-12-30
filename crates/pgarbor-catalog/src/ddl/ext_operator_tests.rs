use super::*;
use crate::testing;
use crate::vrel::pg_proc::PgOperator;
use crate::vrel::{ScanContext, ScanRequest, VirtualRelation};
use crate::NullSessionInfo;
use pgarbor_types::catalog_data::{self, OprKind};
use pgarbor_types::{Datum, IoConfig};

fn tn(name: &str) -> TypeName {
    TypeName { schema: Some("pg_catalog".into()), name: name.into(), ..Default::default() }
}

fn def_op(name: &str, value: Option<DefVal>) -> DefItem {
    DefItem { name: name.into(), value, pos: None, arg_pos: None }
}

fn pg_op_links(env: &CatalogEnv, oid: Oid) -> (Oid, Oid) {
    let io = IoConfig::default();
    let ctx = ScanContext { env, session: &NullSessionInfo, io_config: &io };
    let req = ScanRequest { eq: vec![(0, Datum::Oid(oid))] };
    let rows = PgOperator.scan(&ctx, &req).expect("scan pg_operator");
    assert_eq!(rows.len(), 1);
    let schema = PgOperator.schema().expect("pg_operator schema");
    let com = schema.columns.iter().position(|c| c.name == "oprcom").unwrap();
    let neg = schema.columns.iter().position(|c| c.name == "oprnegate").unwrap();
    let to_oid = |d: &Datum| match d { Datum::Oid(o) => *o, other => panic!("expected oid, got {other:?}") };
    (to_oid(&rows[0][com]), to_oid(&rows[0][neg]))
}

fn builtin_op_defs(left: &str, right: &str, func: &str, link: (&str, &str)) -> Vec<DefItem> {
    vec![
        def_op("leftarg", Some(DefVal::Type { tn: tn(left), setof: false, qname: None })),
        def_op("rightarg", Some(DefVal::Type { tn: tn(right), setof: false, qname: None })),
        def_op("function", Some(DefVal::Oper(QName::new(Some("public".into()), func)))),
        def_op(link.0, Some(DefVal::Oper(QName::new(Some("pg_catalog".into()), link.1)))),
    ]
}

fn create_user_fn(kv: &mut pgarbor_common::MemKv, env: &CatalogEnv, name: &str, args: Vec<Oid>, ret: Oid) -> Result<CatalogEnv> {
    testing::run(kv, env, |t| {
        let oid = t.new_oid()?;
        let func = Function {
            oid, name: name.into(), namespace: 2200, owner: 10, language: crate::builtin::LANG_SQL,
            kind: FuncKind::Function, security_definer: false, leakproof: false, strict: false,
            retset: false, volatility: FuncVolatility::Immutable, parallel: b's', cost: 100.0,
            rows: 0.0, support: 0, ret,
            args: args.into_iter().map(|t| FuncArg { name: String::new(), type_oid: t, mode: ArgMode::In, default: None }).collect(),
            body: "SELECT true".into(), sql_body: None, config: Vec::new(), acl: None,
            depends_on: Vec::new(), extensions: Vec::new(), probin: None,
        };
        t.put(CatalogObject::Function(func))
    }).map(|(_, e)| e)
}

#[test]
fn builtin_operator_link_roundtrip_conflict_and_acl() -> Result<()> {
    let target = catalog_data::OPERATORS
        .iter()
        .find(|o| o.kind == OprKind::Infix && o.result == oids::BOOL && o.commutator == 0 && o.negator == 0)
        .expect("pg18.7 has a binary bool builtin operator with oprcom=0 and oprnegate=0");
    let ltype = catalog_data::builtin_type(target.left).expect("left type").name;
    let rtype = catalog_data::builtin_type(target.right).expect("right type").name;

    let (mut kv, mut env) = testing::bootstrapped()?;
    env = create_user_fn(&mut kv, &env, "bop_comm_fn", vec![target.right, target.left], oids::BOOL)?;
    env = create_user_fn(&mut kv, &env, "bop_neg_fn", vec![target.left, target.right], oids::BOOL)?;
    env = create_user_fn(&mut kv, &env, "bop_badret_fn", vec![target.right, target.left], oids::INT4)?;

    // Non-superuser cannot link into a built-in operator (42501).
    let mut role_oid = 0;
    env = testing::run(&mut kv, &env, |t| {
        role_oid = t.new_oid()?;
        t.put(CatalogObject::Role(Role {
            oid: role_oid, name: "bop_user".into(), superuser: false, inherit: true,
            create_role: false, create_db: false, can_login: true, replication: false,
            bypass_rls: false, conn_limit: -1, password: None, valid_until: None,
            config: Vec::new(), superuser_config: Vec::new(),
        }))?;
        let mut pub_ns = t.snapshot()?.namespace(2200).unwrap().clone();
        pub_ns.acl = Some(vec![AclItem { grantee: 0, grantor: 10, privileges: acl_mode::USAGE | acl_mode::CREATE, grant_options: 0 }]);
        t.put(CatalogObject::Namespace(pub_ns))
    })?.1;
    let non_su = env.with_current_user(role_oid, &crate::search_path::SearchPath::default())?;
    let defs = builtin_op_defs(rtype, ltype, "bop_comm_fn", ("commutator", target.name));
    let err = testing::run(&mut kv, &non_su, |t| t.create_operator(&QName::new(Some("public".into()), "~~+"), &defs).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
    assert!(err.message.contains("must be owner of operator"), "unexpected: {}", err.message);

    // Return-type mismatch is rejected with 42P13.
    let bad_defs = builtin_op_defs(rtype, ltype, "bop_badret_fn", ("commutator", target.name));
    let err = testing::run(&mut kv, &env, |t| t.create_operator(&QName::new(Some("public".into()), "~~?"), &bad_defs).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate, INVALID_FUNCTION_DEFINITION);
    assert!(err.message.contains("does not return the same data type"), "unexpected: {}", err.message);

    // Link commutator and negator simultaneously onto the same built-in operator.
    let mut op_c = 0;
    let mut op_n = 0;
    let comm_defs = builtin_op_defs(rtype, ltype, "bop_comm_fn", ("commutator", target.name));
    env = testing::run(&mut kv, &env, |t| {
        op_c = t.create_operator(&QName::new(Some("public".into()), "~~+"), &comm_defs)?;
        Ok(())
    })?.1;
    assert_eq!(env.operator_info(target.oid).unwrap().commutator, op_c);
    assert_eq!(env.operator_info(target.oid).unwrap().negator, 0);
    assert_eq!(pg_op_links(&env, target.oid), (op_c, 0));

    let neg_defs = builtin_op_defs(ltype, rtype, "bop_neg_fn", ("negator", target.name));
    env = testing::run(&mut kv, &env, |t| {
        op_n = t.create_operator(&QName::new(Some("public".into()), "~~!"), &neg_defs)?;
        Ok(())
    })?.1;
    let info = env.operator_info(target.oid).unwrap();
    assert_eq!((info.commutator, info.negator), (op_c, op_n));
    assert_eq!(pg_op_links(&env, target.oid), (op_c, op_n));
    let cands = env.operator_candidates(Some("pg_catalog"), target.name)?;
    let cand = cands.iter().find(|c| c.oid == target.oid).unwrap();
    assert_eq!((cand.commutator, cand.negator), (op_c, op_n));

    // Second conflicting link is rejected with 42P13 (sees existing BuiltinOperatorLink).
    let err = testing::run(&mut kv, &env, |t| t.create_operator(&QName::new(Some("public".into()), "~~="), &comm_defs).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate, INVALID_FUNCTION_DEFINITION);
    assert!(err.message.contains("is already the commutator of operator"), "unexpected: {}", err.message);

    // DROP first operator clears only commutator; DROP second removes the Ext entry completely.
    env = testing::run(&mut kv, &env, |t| t.drop_ext_object(ObjectAddress::new(ObjClass::Operator, op_c)).map(|_| ()))?.1;
    assert_eq!(pg_op_links(&env, target.oid), (0, op_n));
    assert!(env.snapshot().builtin_operator_link(target.oid).is_some());
    env = testing::run(&mut kv, &env, |t| t.drop_ext_object(ObjectAddress::new(ObjClass::Operator, op_n)).map(|_| ()))?.1;
    assert_eq!(pg_op_links(&env, target.oid), (0, 0));
    assert!(env.snapshot().builtin_operator_link(target.oid).is_none());
    assert_eq!(env.operator_info(target.oid).unwrap().commutator, 0);
    assert_eq!(env.operator_info(target.oid).unwrap().negator, 0);
    Ok(())
}
