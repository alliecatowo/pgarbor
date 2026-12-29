use super::*;
use crate::builtin::{LANG_SQL, PUBLIC_NAMESPACE};
use crate::testing;
use pgarbor_types::oids::{INT4, INT4_ARRAY, TEXT};

fn arg(name: &str, type_oid: Oid, mode: ArgMode) -> FuncArg {
    FuncArg { name: name.to_string(), type_oid, mode, default: None }
}

fn sql_fn(name: &str, args: Vec<FuncArg>, ret: Oid) -> Function {
    Function {
        probin: None,
        oid: 0,
        name: name.to_string(),
        namespace: PUBLIC_NAMESPACE,
        owner: 10,
        kind: FuncKind::Function,
        language: LANG_SQL,
        args,
        ret,
        retset: false,
        volatility: FuncVolatility::Volatile,
        strict: false,
        security_definer: false,
        leakproof: false,
        parallel: b'u',
        cost: 0.0,
        rows: 0.0,
        body: "select 1".to_string(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support: 0,
    }
}

#[test]
fn signature_has_no_spaces() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let sig = format_signature(&env, PUBLIC_NAMESPACE, "g", &[INT4, INT4_ARRAY], false)?;
    assert_eq!(sig, "g(integer,integer[])");
    Ok(())
}

#[test]
fn duplicate_identity_is_42723() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("f", vec![arg("a", INT4, ArgMode::In)], INT4);
    let (_res, env) = testing::run(&mut kv, &env, |t| t.create_function(&f, false).map(|_| ()))?;
    let err = testing::run(&mut kv, &env, |t| t.create_function(&f, false).map(|_| ()))
        .err()
        .expect("second CREATE FUNCTION with the same identity must fail");
    assert_eq!(err.sqlstate.code(), "42723");
    assert_eq!(err.message, "function \"f\" already exists with same argument types");
    Ok(())
}

#[test]
fn replace_cannot_change_return_type() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("f", vec![arg("a", INT4, ArgMode::In)], INT4);
    let (_res, env) = testing::run(&mut kv, &env, |t| t.create_function(&f, false).map(|_| ()))?;
    let g = sql_fn("f", vec![arg("a", INT4, ArgMode::In)], TEXT);
    let err = testing::run(&mut kv, &env, |t| t.create_function(&g, true).map(|_| ()))
        .err()
        .expect("OR REPLACE with a new return type must fail");
    assert_eq!(err.sqlstate.code(), "42P13");
    assert_eq!(err.message, "cannot change return type of existing function");
    assert_eq!(err.hint.as_deref(), Some("Use DROP FUNCTION f(integer) first."));
    Ok(())
}

#[test]
fn output_row_names_unnamed_outputs_by_position() {
    let args = [arg("a", INT4, ArgMode::In), arg("", INT4, ArgMode::Out), arg("label", TEXT, ArgMode::Out)];
    assert_eq!(output_row(&args), vec![("column1".to_string(), INT4), ("label".to_string(), TEXT)]);
}

#[test]
fn replace_cannot_rename_input_parameter() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("f", vec![arg("a", INT4, ArgMode::In)], INT4);
    let (_res, env) = testing::run(&mut kv, &env, |t| t.create_function(&f, false).map(|_| ()))?;
    let g = sql_fn("f", vec![arg("b", INT4, ArgMode::In)], INT4);
    let err = testing::run(&mut kv, &env, |t| t.create_function(&g, true).map(|_| ()))
        .err()
        .expect("OR REPLACE renaming an input parameter must fail");
    assert_eq!(err.sqlstate.code(), "42P13");
    assert_eq!(err.message, "cannot change name of input parameter \"a\"");
    Ok(())
}

#[test]
fn two_out_params_make_record() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("two", vec![arg("x", INT4, ArgMode::Out), arg("y", TEXT, ArgMode::Out)], oids::RECORD);
    let mut oid = 0;
    let (res, _env) = testing::run(&mut kv, &env, |t| {
        oid = t.create_function(&f, false)?;
        Ok(())
    })?;
    let stored = res.snapshot.function(oid).expect("created function is in the snapshot");
    assert_eq!(stored.ret, oids::RECORD);
    assert!(!stored.retset);
    Ok(())
}

#[test]
fn table_sets_retset_and_record() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("t", vec![arg("a", INT4, ArgMode::Table), arg("b", TEXT, ArgMode::Table)], oids::RECORD);
    let mut oid = 0;
    let (res, _env) = testing::run(&mut kv, &env, |t| {
        oid = t.create_function(&f, false)?;
        Ok(())
    })?;
    let stored = res.snapshot.function(oid).expect("created function is in the snapshot");
    assert_eq!(stored.ret, oids::RECORD);
    assert!(stored.retset);
    assert_eq!(stored.rows, 1000.0);
    Ok(())
}

#[test]
fn procedure_without_out_params_returns_void() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut p = sql_fn("p", vec![arg("a", INT4, ArgMode::In)], oids::VOID);
    p.kind = FuncKind::Procedure;
    let mut oid = 0;
    let (res, _env) = testing::run(&mut kv, &env, |t| {
        oid = t.create_function(&p, false)?;
        Ok(())
    })?;
    let stored = res.snapshot.function(oid).expect("created procedure is in the snapshot");
    assert_eq!(stored.ret, oids::VOID);
    assert_eq!(stored.kind, FuncKind::Procedure);
    Ok(())
}

#[test]
fn variadic_must_be_last_input() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("v", vec![arg("xs", INT4_ARRAY, ArgMode::Variadic), arg("b", INT4, ArgMode::In)], INT4);
    let err = testing::run(&mut kv, &env, |t| t.create_function(&f, false).map(|_| ()))
        .err()
        .expect("VARIADIC before another input parameter must fail");
    assert_eq!(err.sqlstate.code(), "42P13");
    assert_eq!(err.message, "VARIADIC parameter must be the last input parameter");
    Ok(())
}

#[test]
fn variadic_must_be_array() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("v", vec![arg("x", INT4, ArgMode::Variadic)], INT4);
    let err = testing::run(&mut kv, &env, |t| t.create_function(&f, false).map(|_| ()))
        .err()
        .expect("VARIADIC over a non-array must fail");
    assert_eq!(err.sqlstate.code(), "42P13");
    assert_eq!(err.message, "VARIADIC parameter must be an array");
    Ok(())
}

#[test]
fn rows_not_applicable_to_scalar_function() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let f = sql_fn("s", vec![arg("a", INT4, ArgMode::In)], INT4);
    let mut oid = 0;
    let (_res, env) = testing::run(&mut kv, &env, |t| {
        oid = t.create_function(&f, false)?;
        Ok(())
    })?;
    let changes = FunctionChanges { rows: Some(5.0), ..Default::default() };
    let err = testing::run(&mut kv, &env, |t| t.alter_function_attrs(oid, &changes))
        .err()
        .expect("ROWS on a non-set function must fail");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "ROWS is not applicable when function does not return a set");
    Ok(())
}
