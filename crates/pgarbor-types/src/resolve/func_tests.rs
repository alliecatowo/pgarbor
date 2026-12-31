use super::*;

fn call(name: &str, args: &[Oid]) -> FuncCall {
    FuncCall { name: name.into(), arg_types: args.to_vec(), arg_names: vec![None; args.len()], variadic_keyword: false }
}

fn resolve(name: &str, args: &[Oid]) -> Result<ResolvedFunc> {
    let env = registry::builtin_env();
    let cands = builtin_candidates(name)?;
    resolve_function(env, &call(name, args), &cands)
}

#[test]
fn exact_variadic_expansion_obeys_search_path() {
    let env = registry::builtin_env();
    let earlier = FuncCandidate {
        oid: 16384, name: "f".into(), arg_types: vec![3905], arg_names: vec![String::new()],
        variadic: 3904, ndefaults: 0, ret: oids::INT4, retset: false, kind: ProcKind::Function, path_pos: 1,
    };
    let later = FuncCandidate {
        oid: 16385, arg_types: vec![3904], variadic: 0, path_pos: 2, ..earlier.clone()
    };
    let resolved = resolve_function(env, &call("f", &[3904]), &[earlier.clone(), later.clone()]).expect("resolve");
    assert_eq!(resolved.oid, 16384);
    let resolved = resolve_function(env, &call("f", &[3904]), &[later.clone(), earlier.clone()]).expect("resolve");
    assert_eq!(resolved.oid, 16384);
    let same_schema = FuncCandidate { path_pos: earlier.path_pos, ..later };
    let resolved = resolve_function(env, &call("f", &[3904]), &[earlier, same_schema]).expect("resolve");
    assert_eq!(resolved.oid, 16385);
}

#[test]
fn abs_unknown_is_float8() {
    let r = resolve("abs", &[oids::UNKNOWN]).unwrap();
    assert_eq!(r.ret.oid, 701);
    assert_eq!(r.coerce_to, vec![701]);
}

#[test]
fn round_unknown_is_float8() {
    let r = resolve("round", &[oids::UNKNOWN]).unwrap();
    assert_eq!(r.ret.oid, 701);
}

#[test]
fn upper_unknown_is_text() {
    let r = resolve("upper", &[oids::UNKNOWN]).unwrap();
    assert_eq!(r.ret.oid, oids::TEXT);
}

#[test]
fn length_int4_not_found() {
    let e = resolve("length", &[oids::INT4]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
    assert_eq!(e.message, "function length(integer) does not exist");
    assert!(e.hint.as_deref().unwrap().starts_with("No function matches"));
}

#[test]
fn unknown_function() {
    let e = resolve("foo", &[oids::INT4]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
    assert_eq!(e.message, "function foo(integer) does not exist");
}

#[test]
fn array_cat_mismatch() {
    let e = resolve("array_cat", &[1007, 1009]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
    assert_eq!(e.message, "function array_cat(integer[], text[]) does not exist");
}

#[test]
fn variadic_expansion_yields_to_declared_single_arg() {
    // int4multirange(int4range) and int4multirange(VARIADIC int4range[]) both fit one range.
    let r = resolve("int4multirange", &[oids::INT4RANGE]).unwrap();
    assert_eq!(r.nvariadic, 0);
    let two = resolve("int4multirange", &[oids::INT4RANGE, oids::INT4RANGE]).unwrap();
    assert_eq!(two.nvariadic, 2);
}

#[test]
fn variadic_array_passed_as_array_matches_no_function() {
    // PG 18.6: `function int4multirange(int4range[]) does not exist`; only VARIADIC passes the array.
    let e = resolve("int4multirange", &[oids::INT4RANGE_ARRAY]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
}

#[test]
fn concat_variadic_any() {
    let r = resolve("concat", &[oids::INT4, oids::UNKNOWN]).unwrap();
    assert_eq!(r.ret.oid, oids::TEXT);
    assert_eq!(r.nvariadic, 0);
    assert_eq!(r.coerce_to, vec![oids::INT4, oids::UNKNOWN]);
}

#[test]
fn any_parameter_keeps_unknown_argument() {
    // `pg_typeof('x')` sees the literal as `unknown` (PG: the `any` argument is not coerced).
    let r = resolve("pg_typeof", &[oids::UNKNOWN]).unwrap();
    assert_eq!(r.coerce_to, vec![oids::UNKNOWN]);
}

#[test]
fn make_interval_named_with_defaults() {
    let env = registry::builtin_env();
    let cands = builtin_candidates("make_interval").unwrap();
    let c = FuncCall {
        name: "make_interval".into(),
        arg_types: vec![oids::INT4],
        arg_names: vec![Some("days".into())],
        variadic_keyword: false,
    };
    let r = resolve_function(env, &c, &cands).unwrap();
    assert_eq!(r.ret.oid, 1186);
    assert_eq!(r.ndefaults_used, 6);
    assert_eq!(r.arg_order[3], 0);
    assert_eq!(r.arg_order[0], DEFAULT_SLOT);
}

#[test]
fn named_arg_unknown_name_fails() {
    let env = registry::builtin_env();
    let cands = builtin_candidates("make_interval").unwrap();
    let c = FuncCall {
        name: "make_interval".into(),
        arg_types: vec![oids::INT4],
        arg_names: vec![Some("nope".into())],
        variadic_keyword: false,
    };
    let e = resolve_function(env, &c, &cands).unwrap_err();
    assert_eq!(e.message, "function make_interval(nope => integer) does not exist");
}

#[test]
fn signature_formatting() {
    let env = registry::builtin_env();
    assert_eq!(signature_string(env, "foo", &[oids::INT4, oids::UNKNOWN]).unwrap(), "foo(integer, unknown)");
}
