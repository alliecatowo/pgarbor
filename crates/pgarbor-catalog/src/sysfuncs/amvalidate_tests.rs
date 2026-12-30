use std::cell::RefCell;

use pgarbor_common::{MemKv, Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::{oids, IoConfig};

use super::amvalidate;
use crate::ddl::ext_spec::{FuncRef, OpClassItemSpec, QName};
use crate::env::CatalogEnv;
use crate::model::ext::{AmOpEntry, AmProcEntry, ExtObject, OpClass, OpFamily};
use crate::model::{ArgMode, CatalogObject, FuncArg, FuncKind, FuncVolatility, Function};
use crate::session::{SequenceStateRow, SessionInfo, SettingRow};
use crate::{builtin, testing};

#[derive(Default)]
struct RecordingSession {
    notices: RefCell<Vec<PgError>>,
}

impl SessionInfo for RecordingSession {
    fn notice(&self, notice: PgError) {
        self.notices.borrow_mut().push(notice);
    }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        Ok(Vec::new())
    }
    fn sequence_state(&self, _oid: Oid) -> Result<Option<SequenceStateRow>> {
        Ok(None)
    }
}

fn call_amvalidate(env: &CatalogEnv, opclass: Oid) -> Result<(bool, Vec<PgError>)> {
    let session = RecordingSession::default();
    let io_config = IoConfig::default();
    let ctx = super::super::CatalogCallCtx { env, session: &session, io_config: &io_config };
    let valid = amvalidate(&ctx, opclass)?;
    Ok((valid, session.notices.into_inner()))
}

fn tn(name: &str) -> pgarbor_types::names::TypeName {
    pgarbor_types::names::TypeName {
        schema: None,
        name: name.into(),
        quoted: false,
        typmods: Vec::new(),
        deferred_typmod: None,
        array_dims: 0,
        interval_range: None,
    }
}

fn install_bloom_with_opclasses() -> Result<(MemKv, CatalogEnv, Oid, Oid, Oid)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let plan = t.plan_extension(false, "bloom", None, None, false)?.expect("bloom plan");
        let _sql = t.install_extension(&plan)?;
        Ok(())
    })?;
    let mut out = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let am = t.create_access_method("bloom", true, &QName::new(None, "blhandler"))?;
        let int4_tn = tn("int4");
        let text_tn = tn("text");
        let eq = QName::new(None, "=");
        let int4_ops = t.create_opclass(
            &QName::new(None, "int4_ops"),
            true,
            &int4_tn,
            "bloom",
            None,
            &[
                OpClassItemSpec::Operator {
                    number: 1,
                    op: eq.clone(),
                    types: Some((Some(int4_tn.clone()), Some(int4_tn.clone()))),
                    order_family: None,
                },
                OpClassItemSpec::Function {
                    number: 1,
                    types: None,
                    func: FuncRef { name: QName::new(None, "hashint4"), args: Some(vec![int4_tn.clone()]) },
                },
            ],
        )?;
        let text_ops = t.create_opclass(
            &QName::new(None, "text_ops"),
            true,
            &text_tn,
            "bloom",
            None,
            &[
                OpClassItemSpec::Operator {
                    number: 1,
                    op: eq,
                    types: Some((Some(text_tn.clone()), Some(text_tn.clone()))),
                    order_family: None,
                },
                OpClassItemSpec::Function {
                    number: 1,
                    types: None,
                    func: FuncRef { name: QName::new(None, "hashtext"), args: Some(vec![text_tn.clone()]) },
                },
            ],
        )?;
        out = Some((am, int4_ops, text_ops));
        Ok(())
    })?;
    let (am, int4_ops, text_ops) = out.expect("bloom objects");
    Ok((kv, env, am, int4_ops, text_ops))
}

#[test]
fn valid_bloom_opclasses_return_true_with_no_notices() -> Result<()> {
    let (_kv, env, _am, int4_ops, text_ops) = install_bloom_with_opclasses()?;
    for opclass in [int4_ops, text_ops] {
        let (valid, notices) = call_amvalidate(&env, opclass)?;
        assert!(valid, "opclass {opclass} should validate true");
        assert!(notices.is_empty(), "expected no notices, got {notices:?}");
    }
    Ok(())
}

#[test]
fn invalid_bloom_opclass_reports_exact_blvalidate_notices() -> Result<()> {
    let (mut kv, env, am, _int4_ops, _text_ops) = install_bloom_with_opclasses()?;
    let mut bad_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let fam_oid = t.new_oid()?;
        let cls_oid = t.new_oid()?;
        let p1_oid = t.new_oid()?;
        let p2_oid = t.new_oid()?;
        let o1_oid = t.new_oid()?;
        let hashint4 = t.env()?.snapshot().data().functions.values().find(|f| f.name == "hashint4").map(|f| f.oid);
        let hashint4 = hashint4.unwrap_or(450);
        // PG 18.7 built-in int4eq operator OID = 96.
        let int4eq = 96;
        t.put_ext(ExtObject::OpFamily(OpFamily {
            oid: fam_oid,
            method: am,
            name: "bad_bloom_fam".into(),
            namespace: builtin::PUBLIC_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            operators: vec![AmOpEntry {
                oid: o1_oid,
                lefttype: oids::INT4,
                righttype: oids::INT4,
                strategy: 2,
                purpose: b's',
                operator: int4eq,
                sortfamily: 0,
                opclass: cls_oid,
            }],
            procs: vec![
                // Cross-type registration (int4, int8) triggers both cross-type and missing hash proc 1.
                AmProcEntry {
                    oid: p1_oid,
                    lefttype: oids::INT4,
                    righttype: oids::INT8,
                    procnum: 1,
                    proc: hashint4,
                    opclass: cls_oid,
                },
                // Invalid support number 3.
                AmProcEntry {
                    oid: p2_oid,
                    lefttype: oids::INT4,
                    righttype: oids::INT4,
                    procnum: 3,
                    proc: hashint4,
                    opclass: cls_oid,
                },
            ],
        }))?;
        t.put_ext(ExtObject::OpClass(OpClass {
            oid: cls_oid,
            method: am,
            name: "bad_bloom_ops".into(),
            namespace: builtin::PUBLIC_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            family: fam_oid,
            input_type: oids::INT4,
            is_default: false,
            key_type: 0,
        }))?;
        bad_oid = cls_oid;
        Ok(())
    })?;

    let (valid, notices) = call_amvalidate(&env, bad_oid)?;
    assert!(!valid, "invalid bloom opclass must return false");
    assert!(notices.iter().all(|n| n.severity == Severity::Info && n.sqlstate == SqlState::INVALID_OBJECT_DEFINITION));
    let msgs: Vec<&str> = notices.iter().map(|n| n.message.as_str()).collect();
    assert_eq!(
        msgs,
        vec![
            "bloom opfamily bad_bloom_fam contains support procedure hashint4(integer) with cross-type registration",
            "bloom opfamily bad_bloom_fam contains function hashint4(integer) with invalid support number 3",
            "bloom opfamily bad_bloom_fam contains operator =(integer,integer) with invalid strategy number 2",
            "bloom opclass bad_bloom_ops is missing support function 1",
        ]
    );
    Ok(())
}

#[test]
fn custom_index_am_without_amvalidate_returns_xx000() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut cls_oid = 0;
    let mut am_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let handler_oid = t.new_oid()?;
        let handler = Function {
            probin: None,
            oid: handler_oid,
            name: "custom_am_handler".into(),
            namespace: builtin::PUBLIC_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            kind: FuncKind::Function,
            language: builtin::LANG_INTERNAL,
            args: vec![FuncArg { name: String::new(), type_oid: oids::INTERNAL, mode: ArgMode::In, default: None }],
            ret: oids::INDEX_AM_HANDLER,
            retset: false,
            volatility: FuncVolatility::Volatile,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 1.0,
            rows: 0.0,
            body: "custom_am_handler".into(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        };
        t.put(CatalogObject::Function(handler))?;
        let am = t.create_access_method("custom_am", true, &QName::new(None, "custom_am_handler"))?;
        let fam_oid = t.new_oid()?;
        let opclass_oid = t.new_oid()?;
        t.put_ext(ExtObject::OpFamily(OpFamily {
            oid: fam_oid,
            method: am,
            name: "custom_fam".into(),
            namespace: builtin::PUBLIC_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            operators: Vec::new(),
            procs: Vec::new(),
        }))?;
        t.put_ext(ExtObject::OpClass(OpClass {
            oid: opclass_oid,
            method: am,
            name: "custom_ops".into(),
            namespace: builtin::PUBLIC_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            family: fam_oid,
            input_type: oids::INT4,
            is_default: false,
            key_type: 0,
        }))?;
        am_oid = am;
        cls_oid = opclass_oid;
        Ok(())
    })?;

    let err = call_amvalidate(&env, cls_oid).err().expect("custom AM should error");
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(err.message, format!("function amvalidate is not defined for index access method {am_oid}"));
    Ok(())
}
