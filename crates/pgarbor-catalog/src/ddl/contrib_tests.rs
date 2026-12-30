use super::CONTROLS;
use std::collections::BTreeMap;
use std::path::Path;

/// Pinned `trusted` flags from PostgreSQL 18.7 `contrib/**/*.control` and
/// `src/pl/plpgsql/src/plpgsql.control` (missing `trusted = true` defaults to `false`).
const PG18_TRUSTED: &[(&str, bool)] = &[
    ("amcheck", false), ("autoinc", false), ("bloom", false),
    ("btree_gin", true), ("btree_gist", true), ("citext", true),
    ("cube", true), ("dblink", false), ("dict_int", true),
    ("dict_xsyn", false), ("earthdistance", false), ("file_fdw", false),
    ("fuzzystrmatch", true), ("hstore", true), ("insert_username", false),
    ("intagg", false), ("intarray", true), ("isn", true),
    ("lo", true), ("ltree", true), ("moddatetime", false),
    ("pageinspect", false), ("pg_buffercache", false), ("pg_freespacemap", false),
    ("pg_logicalinspect", false), ("pg_prewarm", false), ("pg_stat_statements", false),
    ("pg_surgery", false), ("pg_trgm", true), ("pg_visibility", false),
    ("pg_walinspect", false), ("pgcrypto", true), ("pgrowlocks", false),
    ("pgstattuple", false), ("plpgsql", true), ("postgres_fdw", false),
    ("refint", false), ("seg", true), ("sslinfo", false),
    ("tablefunc", true), ("tcn", true), ("tsm_system_rows", true),
    ("tsm_system_time", true), ("unaccent", true), ("uuid-ossp", true),
    ("xml2", false),
];

/// Bundled third-party extensions not shipped in PostgreSQL 18.7 core/contrib.
const EXTERNAL_EXTENSIONS: &[(&str, bool)] = &[
    ("pg_cron", false), ("pg_jsonschema", true), ("pg_net", false),
    ("pgjwt", true), ("supabase_vault", true), ("vector", true),
];

fn parse_control_trusted(path: &Path) -> bool {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => panic!("cannot read {}: {e}", path.display()),
    };
    let mut trusted = false;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(val) = line.strip_prefix("trusted")
            && let Some(val) = val.trim_start().strip_prefix('=')
        {
            trusted = val.trim() == "true";
        }
    }
    trusted
}

fn collect_controls(dir: &Path, out: &mut BTreeMap<String, bool>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_controls(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("control")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            out.insert(stem.to_string(), parse_control_trusted(&path));
        }
    }
}

#[test]
fn contrib_trusted_flags_match_pg18() {
    let mut expected: BTreeMap<&str, bool> = BTreeMap::new();
    for &(name, trusted) in PG18_TRUSTED.iter().chain(EXTERNAL_EXTENSIONS.iter()) {
        assert!(expected.insert(name, trusted).is_none(), "duplicate extension entry: {name}");
    }
    assert_eq!(CONTROLS.len(), 52, "expected 52 bundled extensions");
    assert_eq!(CONTROLS.len(), expected.len(), "every extension must be classified");

    for ctrl in CONTROLS {
        let &want = expected
            .get(ctrl.name)
            .unwrap_or_else(|| panic!("extension {} missing from parity table", ctrl.name));
        assert_eq!(
            ctrl.trusted, want,
            "extension {} trusted flag mismatch: got {}, expected {}",
            ctrl.name, ctrl.trusted, want
        );
    }

    // Cross-check directly against the local PostgreSQL 18.7 source tree when present.
    let pg_root = Path::new("/Users/allie/Develop/pgarbor/.claude/swarm/downloads/pg187/postgresql-18.7");
    if pg_root.is_dir() {
        let mut from_pg = BTreeMap::new();
        collect_controls(&pg_root.join("contrib"), &mut from_pg);
        let plpgsql_ctrl = pg_root.join("src/pl/plpgsql/src/plpgsql.control");
        if plpgsql_ctrl.is_file() {
            from_pg.insert("plpgsql".to_string(), parse_control_trusted(&plpgsql_ctrl));
        }
        for &(name, pinned_trusted) in PG18_TRUSTED {
            let &pg_trusted = from_pg
                .get(name)
                .unwrap_or_else(|| panic!("PG 18.7 control file missing for {name}"));
            assert_eq!(
                pg_trusted, pinned_trusted,
                "pinned table disagrees with PG 18.7 control file for {name}"
            );
        }
    }
}

#[test]
fn bloom_am_and_opclasses_install_and_drop() -> pgarbor_common::Result<()> {
    use super::super::ext_spec::{FuncRef, OpClassItemSpec, QName};
    use crate::testing;
    use pgarbor_types::names::TypeName;

    let (mut kv, env) = testing::bootstrapped()?;
    let before = env.snapshot().clone();
    let mut plan_out = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let plan = t.plan_extension(false, "bloom", None, None, false)?.expect("plan");
        let _sql = t.install_extension(&plan)?;
        plan_out = Some(plan);
        Ok(())
    })?;
    let plan = plan_out.expect("plan captured");
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let am = t.create_access_method("bloom", true, &QName::new(None, "blhandler"))?;
        let e = t.env()?;
        assert!(crate::index_am::is_bloom_am(&e, am));
        assert!(crate::index_am::method_of(&e, am).is_none());

        let tn = |name: &str| TypeName { schema: None, name: name.into(), quoted: false, typmods: Vec::new(), deferred_typmod: None, array_dims: 0, interval_range: None };
        let int4_tn = tn("int4");
        let text_tn = tn("text");
        let eq = QName::new(None, "=");
        t.create_opclass(
            &QName::new(None, "int4_ops"),
            true,
            &int4_tn,
            "bloom",
            None,
            &[
                OpClassItemSpec::Operator { number: 1, op: eq.clone(), types: Some((Some(int4_tn.clone()), Some(int4_tn.clone()))), order_family: None },
                OpClassItemSpec::Function { number: 1, types: None, func: FuncRef { name: QName::new(None, "hashint4"), args: Some(vec![int4_tn.clone()]) } },
            ],
        )?;
        t.create_opclass(
            &QName::new(None, "text_ops"),
            true,
            &text_tn,
            "bloom",
            None,
            &[
                OpClassItemSpec::Operator { number: 1, op: eq, types: Some((Some(text_tn.clone()), Some(text_tn.clone()))), order_family: None },
                OpClassItemSpec::Function { number: 1, types: None, func: FuncRef { name: QName::new(None, "hashtext"), args: Some(vec![text_tn.clone()]) } },
            ],
        )?;
        // PG bloom supports only proc 1 (hash) and proc 2 (options); proc 3 must be rejected.
        let bad = t.create_opclass(
            &QName::new(None, "bad_int4_ops"),
            false,
            &int4_tn,
            "bloom",
            None,
            &[OpClassItemSpec::Function { number: 3, types: None, func: FuncRef { name: QName::new(None, "hashint4"), args: Some(vec![int4_tn.clone()]) } }],
        );
        assert!(bad.is_err(), "bloom must reject support function number 3");
        t.adopt_script_objects(&plan, &before)
    })?;
    assert!(env.access_method_oid("bloom").is_some());
    let (_, env) = testing::run(&mut kv, &env, |t| t.drop_extensions(false, &["bloom".into()], false))?;
    assert!(env.access_method_oid("bloom").is_none());
    assert!(env.extension_oid("bloom").is_none());
    Ok(())
}

#[test]
fn isn_types_wire_distinct_output_oids_and_symbols() -> pgarbor_common::Result<()> {
    use crate::model::TypeDef;
    use crate::testing;
    use std::collections::BTreeSet;

    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let plan = t.plan_extension(false, "isn", None, None, false)?.expect("plan");
        let _sql = t.install_extension(&plan)?;
        Ok(())
    })?;
    let snap = env.snapshot();
    let expected = [
        ("ean13", "ean13_out"),
        ("isbn13", "isbn13_out"),
        ("ismn13", "ismn13_out"),
        ("issn13", "issn13_out"),
        ("isbn", "isbn_out"),
        ("ismn", "ismn_out"),
        ("issn", "issn_out"),
        ("upc", "upc_out"),
    ];
    let mut seen_oids = BTreeSet::new();
    for (ty_name, sym) in expected {
        let ty = snap
            .data()
            .types
            .values()
            .find(|t| t.name == ty_name)
            .unwrap_or_else(|| panic!("type {ty_name} missing"));
        let TypeDef::Base(base) = &ty.def else {
            panic!("type {ty_name} is not base");
        };
        assert_eq!(base.output_symbol, sym, "wrong output_symbol for {ty_name}");
        assert!(seen_oids.insert(base.output), "duplicate typoutput OID for {ty_name}");
        let out_fn = snap.function(base.output).expect("output function exists");
        assert_eq!(out_fn.args.first().map(|a| a.type_oid), Some(ty.oid), "output fn arg type mismatch for {ty_name}");
    }
    Ok(())
}

#[test]
fn adopt_script_objects_covers_namespaces_sequences_and_indexes() -> pgarbor_common::Result<()> {
    use crate::ddl::spec::{ColumnSpec, CreateSequenceSpec, CreateTableSpec};
    use crate::model::{ObjClass, ObjectAddress, Persistence, RelKind};
    use crate::testing;
    use pgarbor_types::TypeId;

    let (mut kv, env) = testing::bootstrapped()?;
    // Pre-existing table to test adopting a standalone index added to it.
    let mut existing_tbl_out = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let tbl = t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "preexisting".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        existing_tbl_out = Some(tbl.expect("created").table);
        Ok(())
    })?;
    let existing_tbl = existing_tbl_out.expect("existing table");
    let before = env.snapshot().clone();
    let mut plan_out = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let plan = t.plan_extension(false, "pg_cron", None, None, false)?.expect("plan");
        let _sql = t.install_extension(&plan)?;
        plan_out = Some(plan);
        Ok(())
    })?;
    let plan = plan_out.expect("plan captured");
    let mut created_out = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let ns_oid = t.create_schema("cron_test_ns", 10, false)?.expect("ns");
        let seq_oid = t
            .create_sequence(&CreateSequenceSpec {
                namespace: ns_oid,
                name: "jobid_seq".into(),
                owner: 10,
                persistence: Persistence::Permanent,
                options: Default::default(),
                owned_by: None,
                if_not_exists: false,
            })?
            .expect("seq");
        let owned_seq_oid = t
            .create_sequence(&CreateSequenceSpec {
                namespace: 2200,
                name: "preexisting_id_seq".into(),
                owner: 10,
                persistence: Persistence::Permanent,
                options: Default::default(),
                owned_by: Some((existing_tbl, 1)),
                if_not_exists: false,
            })?
            .expect("owned seq");
        let idx_oid = t.new_oid()?;
        t.put(crate::model::CatalogObject::Index(crate::model::Index {
            oid: idx_oid,
            name: "preexisting_id_idx".into(),
            table: existing_tbl,
            namespace: 2200,
            owner: 10,
            persistence: Persistence::Permanent,
            method: crate::model::IndexMethod::Btree,
            user_am: 0,
            unique: false,
            nulls_not_distinct: false,
            primary: false,
            exclusion: false,
            immediate: true,
            clustered: false,
            replident: false,
            constraint: None,
            n_key_columns: 1,
            keys: vec![crate::model::IndexKey {
                column: Some(1),
                expr: None,
                name: "id".into(),
                type_id: TypeId::INT4,
                collation: 0,
                expr_collation: 0,
                opclass: 1978,
                opclass_options: Vec::new(),
                descending: false,
                nulls_first: false,
                stat_target: None,
                entry_collation: 0,
            }],
            predicate: None,
            options: Vec::new(),
            valid: true,
            state: crate::model::IndexState::Ready,
            parent: 0,
            tablespace: 0,
            filenode: 0,
            citext_by_ctype: true,
            checked_with: 0,
            keys_by_opclass: true,
        }))?;
        t.adopt_script_objects(&plan, &before)?;
        created_out = Some((ns_oid, seq_oid, owned_seq_oid, idx_oid));
        Ok(())
    })?;
    let (ns_oid, seq_oid, owned_seq_oid, idx_oid) = created_out.expect("created");
    let snap = env.snapshot();
    let ext = snap.user_extensions().find(|e| e.name == "pg_cron").expect("pg_cron");
    assert!(ext.members.contains(&ObjectAddress::new(ObjClass::Namespace, ns_oid)));
    assert!(ext.members.contains(&ObjectAddress::relation(seq_oid)));
    assert!(ext.members.contains(&ObjectAddress::relation(owned_seq_oid)));
    assert!(ext.members.contains(&ObjectAddress::relation(idx_oid)));

    let (_, env) = testing::run(&mut kv, &env, |t| t.drop_extensions(false, &["pg_cron".into()], false))?;
    let snap = env.snapshot();
    assert!(snap.namespace(ns_oid).is_none());
    assert!(snap.sequence(seq_oid).is_none());
    assert!(snap.sequence(owned_seq_oid).is_none());
    assert!(snap.index(idx_oid).is_none());
    Ok(())
}

#[test]
fn supabase_vault_metadata_and_extschema_substitution() -> pgarbor_common::Result<()> {
    use crate::testing;

    let ctrl = CONTROLS.iter().find(|c| c.name == "supabase_vault").expect("supabase_vault");
    assert!(!ctrl.relocatable, "supabase_vault must not be relocatable");
    assert!(ctrl.trusted, "supabase_vault remains trusted per PG control metadata");
    let create_sql = ctrl.sql.iter().find(|s| s.contains("FUNCTION vault.create_secret")).expect("create_secret");
    let update_sql = ctrl.sql.iter().find(|s| s.contains("FUNCTION vault.update_secret")).expect("update_secret");
    assert!(create_sql.contains("SECURITY DEFINER"));
    assert!(update_sql.contains("SECURITY DEFINER"));

    let (mut kv, env) = testing::bootstrapped()?;
    let mut ns_oid_out = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        ns_oid_out = Some(t.create_schema("My Ext", 10, false)?.expect("ns"));
        Ok(())
    })?;
    let ns_oid = ns_oid_out.expect("ns_oid");
    let mut plan_out = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        plan_out = Some(t.plan_extension(false, "pg_freespacemap", Some("My Ext"), None, false)?.expect("plan"));
        Ok(())
    })?;
    let plan = plan_out.expect("plan");
    assert_eq!(
        plan.substitute_extschema(&env, "SELECT @extschema@.pg_freespace(rel, 0)")?,
        r#"SELECT "My Ext".pg_freespace(rel, 0)"#
    );
    assert_eq!(plan.namespace, ns_oid);
    Ok(())
}

#[test]
fn plpgsql_requires_and_postgres_fdw_1_1_to_1_2_update() -> pgarbor_common::Result<()> {
    use crate::testing;
    let plpgsql_exts = ["amcheck", "pg_buffercache", "pg_freespacemap", "pg_prewarm", "pg_visibility", "pgrowlocks", "pgstattuple", "sslinfo"];
    for name in plpgsql_exts {
        let ctrl = CONTROLS.iter().find(|c| c.name == name).expect("control");
        assert!(ctrl.requires.contains(&"plpgsql"), "{name} must require plpgsql");
    }
    let (mut kv, env) = testing::bootstrapped()?;
    // Without plpgsql, CREATE EXTENSION fails cleanly; CASCADE plans installing plpgsql first.
    let (_, env) = testing::run(&mut kv, &env, |t| t.drop_extensions(false, &["plpgsql".into()], false))?;
    let _ = testing::run(&mut kv, &env, |t| {
        let err = t.plan_extension(false, "amcheck", None, None, false).err().expect("missing plpgsql");
        assert!(err.message.contains("required extension \"plpgsql\" is not installed"), "got {}", err.message);
        let plan = t.plan_extension(false, "amcheck", None, None, true)?.expect("cascade plan");
        assert_eq!(plan.missing, vec!["plpgsql"]);
        Ok(())
    })?;
    // Install postgres_fdw 1.1 and verify ALTER EXTENSION UPDATE TO '1.2' replaces get_connections.
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let plan = t.plan_extension(false, "postgres_fdw", None, Some("1.1"), false)?.expect("plan 1.1");
        t.install_extension(&plan)?;
        Ok(())
    })?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let upd = t.plan_extension_update("postgres_fdw", Some("1.2"))?.expect("plan 1.1->1.2");
        t.update_extension(&upd)
    })?;
    let snap = env.snapshot();
    let ext = snap.user_extensions().find(|e| e.name == "postgres_fdw").expect("postgres_fdw");
    assert_eq!(ext.version, "1.2");
    let conns: Vec<_> = snap.data().functions.values().filter(|f| f.name == "postgres_fdw_get_connections").collect();
    assert_eq!(conns.len(), 1, "old 0-arg postgres_fdw_get_connections must be dropped");
    assert_eq!(conns[0].body, "postgres_fdw_get_connections_1_2");
    assert_eq!(conns[0].args.iter().filter(|a| a.mode == crate::model::ArgMode::In).count(), 1);
    Ok(())
}
