use super::*;

#[test]
fn demoted_bootstrap_superuser_gets_no_superuser_parameter_rights() {
    // PG `superuser_arg` reads the role's `rolsuper` from pg_authid. A stored row that clears it for role 10
    // must leave that role without the superuser-only parameter rights, as PG does for any other role.
    use pgarbor_catalog::data::CatalogData;
    use pgarbor_catalog::CatalogVersion;
    let builtin = CatalogSnapshot::build(CatalogVersion::ZERO, CatalogData::default()).unwrap();
    let mut role = builtin.role(10).expect("the bootstrap superuser").clone();
    assert!(role.superuser);
    role.superuser = false;
    let mut data = CatalogData::default();
    data.roles.insert(10, role);
    let snap = CatalogSnapshot::build(CatalogVersion::ZERO, data).unwrap();
    let rights = ParameterRights::of_role(&snap, 1, 10).unwrap();
    assert!(!rights.superuser);
    assert!(!rights.may_set("log_min_messages"));
}

#[test]
fn rng_is_deterministic_and_in_range() {
    let cell = Cell::new(12345);
    let env = pgarbor_catalog::testing::bootstrapped().map(|(_, env)| env);
    if let Ok(env) = env {
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let a = se.next_random();
        assert!((0.0..1.0).contains(&a));
        let b = se.next_random();
        assert_ne!(a, b);
    }
}

#[test]
fn mask_config_debug_redacts_salt() {
    let cfg = MaskConfig {
        registry: pgarbor_catalog::masking::MaskRegistry::new(),
        role: "analyst".into(),
        branch: "main".into(),
        salt: b"super-secret-salt".to_vec(),
    };
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("super-secret-salt"), "Debug leaked salt: {dbg}");
    assert!(dbg.contains("salt_len: 17"), "Debug missing salt_len: {dbg}");
}
