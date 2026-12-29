use super::*;
use crate::env::CatalogEnv;
use crate::testing;

fn opts() -> SequenceOptions {
    SequenceOptions::default()
}

fn existing_seq(type_oid: Oid, increment: i64, min: i64, max: i64, start: i64, cache: i64, cycle: bool) -> Sequence {
    Sequence {
        oid: 16384,
        name: "s".to_string(),
        namespace: 2200,
        owner: 10,
        persistence: Persistence::Permanent,
        type_oid,
        start,
        increment,
        min,
        max,
        cache,
        cycle,
        owned_by: None,
        identity: false,
        acl: None,
        column_acls: Default::default(),
    }
}

/// The error of a resolution that must fail.
fn expect_err(r: Result<ResolvedSequence>) -> Result<PgError> {
    match r {
        Ok(_) => Err(PgError::internal("resolution unexpectedly succeeded")),
        Err(e) => Ok(e),
    }
}

fn assert_rejected(r: Result<ResolvedSequence>, state: SqlState, msg: &str) -> Result<()> {
    let e = expect_err(r)?;
    assert_eq!(e.sqlstate.code(), state.code());
    assert_eq!(e.message, msg);
    Ok(())
}

fn public_ns(env: &CatalogEnv) -> Result<Oid> {
    env.snapshot()
        .namespace_by_name("public")
        .map(|n| n.oid)
        .ok_or_else(|| PgError::internal("public schema missing"))
}

fn create_spec(ns: Oid, owner: Oid, name: &str, if_not_exists: bool) -> CreateSequenceSpec {
    CreateSequenceSpec {
        namespace: ns,
        name: name.to_string(),
        owner,
        persistence: Persistence::Permanent,
        options: SequenceOptions::default(),
        owned_by: None,
        if_not_exists,
    }
}

#[test]
fn defaults_bigint_ascending() -> Result<()> {
    let r = resolve_sequence_options(&opts(), None, None)?;
    assert_eq!(
        r,
        ResolvedSequence {
            type_oid: INT8,
            start: 1,
            increment: 1,
            min: 1,
            max: i64::MAX,
            cache: 1,
            cycle: false,
            restart: None,
        }
    );
    Ok(())
}

#[test]
fn defaults_descending() -> Result<()> {
    let o = SequenceOptions { increment: Some(-1), ..opts() };
    let r = resolve_sequence_options(&o, None, None)?;
    assert_eq!((r.increment, r.max, r.min, r.start), (-1, -1, i64::MIN, -1));
    Ok(())
}

#[test]
fn as_smallint_defaults_to_type_bounds() -> Result<()> {
    let o = SequenceOptions { type_oid: Some(INT2), ..opts() };
    let r = resolve_sequence_options(&o, None, None)?;
    assert_eq!((r.type_oid, r.min, r.max, r.start), (INT2, 1, 32767, 1));
    Ok(())
}

#[test]
fn as_integer_descending_defaults() -> Result<()> {
    let o = SequenceOptions { type_oid: Some(INT4), increment: Some(-2), ..opts() };
    let r = resolve_sequence_options(&o, None, None)?;
    assert_eq!((r.min, r.max, r.start), (i32::MIN as i64, -1, -1));
    Ok(())
}

#[test]
fn maxvalue_out_of_range_for_smallint() -> Result<()> {
    let o = SequenceOptions {
        type_oid: Some(INT2),
        maxvalue: Some(SeqBound::Value(100000)),
        ..opts()
    };
    assert_rejected(
        resolve_sequence_options(&o, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "MAXVALUE (100000) is out of range for sequence data type smallint",
    )
}

#[test]
fn minvalue_out_of_range_for_integer() -> Result<()> {
    let o = SequenceOptions {
        type_oid: Some(INT4),
        minvalue: Some(SeqBound::Value(i32::MIN as i64 - 1)),
        ..opts()
    };
    assert_rejected(
        resolve_sequence_options(&o, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "MINVALUE (-2147483649) is out of range for sequence data type integer",
    )
}

#[test]
fn increment_zero_rejected() -> Result<()> {
    let o = SequenceOptions { increment: Some(0), ..opts() };
    assert_rejected(resolve_sequence_options(&o, None, None), SqlState::INVALID_PARAMETER_VALUE, "INCREMENT must not be zero")
}

#[test]
fn min_not_less_than_max_rejected() -> Result<()> {
    let o = SequenceOptions {
        minvalue: Some(SeqBound::Value(10)),
        maxvalue: Some(SeqBound::Value(5)),
        ..opts()
    };
    assert_rejected(
        resolve_sequence_options(&o, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "MINVALUE (10) must be less than MAXVALUE (5)",
    )
}

#[test]
fn start_below_default_min_rejected() -> Result<()> {
    let o = SequenceOptions { start: Some(0), ..opts() };
    assert_rejected(
        resolve_sequence_options(&o, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "START value (0) cannot be less than MINVALUE (1)",
    )
}

#[test]
fn start_above_max_rejected() -> Result<()> {
    let o = SequenceOptions { maxvalue: Some(SeqBound::Value(10)), start: Some(100), ..opts() };
    assert_rejected(
        resolve_sequence_options(&o, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "START value (100) cannot be greater than MAXVALUE (10)",
    )
}

#[test]
fn no_maxvalue_resets_to_default() -> Result<()> {
    let o = SequenceOptions { maxvalue: Some(SeqBound::Default), ..opts() };
    let r = resolve_sequence_options(&o, None, None)?;
    assert_eq!(r.max, i64::MAX);
    let old = existing_seq(INT8, 1, 1, 500, 1, 1, false);
    let r2 = resolve_sequence_options(&o, Some(&old), None)?;
    assert_eq!(r2.max, i64::MAX);
    Ok(())
}

#[test]
fn bad_type_messages() -> Result<()> {
    let o = SequenceOptions { type_oid: Some(25), ..opts() };
    assert_rejected(
        resolve_sequence_options(&o, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "sequence type must be smallint, integer, or bigint",
    )?;
    assert_rejected(
        resolve_sequence_options(&o, None, Some(INT4)),
        SqlState::INVALID_PARAMETER_VALUE,
        "identity column type must be smallint, integer, or bigint",
    )
}

#[test]
fn forced_type_used_for_serial_and_identity() -> Result<()> {
    let r = resolve_sequence_options(&opts(), None, Some(INT2))?;
    assert_eq!((r.type_oid, r.max), (INT2, 32767));
    Ok(())
}

#[test]
fn cache_must_be_positive() -> Result<()> {
    let o = SequenceOptions { cache: Some(0), ..opts() };
    assert_rejected(
        resolve_sequence_options(&o, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "CACHE (0) must be greater than zero",
    )
}

#[test]
fn restart_forms_and_range() -> Result<()> {
    let bare = SequenceOptions { start: Some(5), restart: Some(None), ..opts() };
    let old = existing_seq(INT8, 1, 1, i64::MAX, 1, 1, false);
    assert_eq!(resolve_sequence_options(&bare, Some(&old), None)?.restart, Some(5));
    let with = SequenceOptions { restart: Some(Some(7)), ..opts() };
    assert_eq!(resolve_sequence_options(&with, Some(&old), None)?.restart, Some(7));
    let none = opts();
    assert_eq!(resolve_sequence_options(&none, Some(&old), None)?.restart, None);
    let bad = SequenceOptions { maxvalue: Some(SeqBound::Value(10)), restart: Some(Some(100)), ..opts() };
    assert_rejected(
        resolve_sequence_options(&bad, None, None),
        SqlState::INVALID_PARAMETER_VALUE,
        "RESTART value (100) cannot be greater than MAXVALUE (10)",
    )
}

#[test]
fn alter_without_options_keeps_definition() -> Result<()> {
    let old = existing_seq(INT8, 1, 1, i64::MAX, 5, 3, true);
    let r = resolve_sequence_options(&opts(), Some(&old), None)?;
    assert_eq!(
        r,
        ResolvedSequence {
            type_oid: INT8,
            start: 5,
            increment: 1,
            min: 1,
            max: i64::MAX,
            cache: 3,
            cycle: true,
            restart: None,
        }
    );
    Ok(())
}

#[test]
fn alter_as_integer_moves_default_bounds() -> Result<()> {
    let old = existing_seq(INT8, 1, 1, i64::MAX, 1, 1, false);
    let o = SequenceOptions { type_oid: Some(INT4), ..opts() };
    let r = resolve_sequence_options(&o, Some(&old), None)?;
    assert_eq!((r.type_oid, r.min, r.max, r.start), (INT4, 1, i32::MAX as i64, 1));
    Ok(())
}

#[test]
fn alter_as_smallint_keeps_explicit_bounds_when_in_range() -> Result<()> {
    let old = existing_seq(INT8, 1, 1, 1000, 1, 1, false);
    let o = SequenceOptions { type_oid: Some(INT2), ..opts() };
    let r = resolve_sequence_options(&o, Some(&old), None)?;
    assert_eq!((r.type_oid, r.min, r.max), (INT2, 1, 1000));
    Ok(())
}

#[test]
fn alter_as_smallint_rejects_explicit_bound_out_of_range() -> Result<()> {
    let old = existing_seq(INT8, 1, 1, 100000, 1, 1, false);
    let o = SequenceOptions { type_oid: Some(INT2), ..opts() };
    assert_rejected(
        resolve_sequence_options(&o, Some(&old), None),
        SqlState::INVALID_PARAMETER_VALUE,
        "MAXVALUE (100000) is out of range for sequence data type smallint",
    )
}

#[test]
fn alter_without_start_keeps_start_and_checks_it() -> Result<()> {
    let old = existing_seq(INT8, 1, 1, i64::MAX, 50, 1, false);
    let o = SequenceOptions { maxvalue: Some(SeqBound::Value(10)), ..opts() };
    assert_rejected(
        resolve_sequence_options(&o, Some(&old), None),
        SqlState::INVALID_PARAMETER_VALUE,
        "START value (50) cannot be greater than MAXVALUE (10)",
    )
}

#[test]
fn alter_bare_restart_uses_start() -> Result<()> {
    let old = existing_seq(INT8, 1, 1, i64::MAX, 5, 1, false);
    let o = SequenceOptions { restart: Some(None), ..opts() };
    assert_eq!(resolve_sequence_options(&o, Some(&old), None)?.restart, Some(5));
    Ok(())
}

#[test]
fn create_sequence_queues_state_and_stores_definition() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ns = public_ns(&env)?;
    let spec = create_spec(ns, env.current_user(), "s1", false);
    let mut created: Option<Oid> = None;
    let (res, env2) = testing::run(&mut kv, &env, |t| {
        created = t.create_sequence(&spec)?;
        Ok(())
    })?;
    let oid = created.ok_or_else(|| PgError::internal("no sequence oid returned"))?;
    assert!(res.outcome.follow_ups.contains(&FollowUp::CreateSequenceState { sequence: oid }));
    let s = env2.snapshot().sequence(oid).ok_or_else(|| PgError::internal("sequence not stored"))?;
    assert_eq!((s.name.as_str(), s.start, s.min, s.max, s.cache, s.cycle), ("s1", 1, 1, i64::MAX, 1, false));
    Ok(())
}

#[test]
fn create_sequence_duplicate_name_is_42p07() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ns = public_ns(&env)?;
    let spec = create_spec(ns, env.current_user(), "s1", false);
    let (_, env2) = testing::run(&mut kv, &env, |t| t.create_sequence(&spec).map(|_| ()))?;
    let err = match testing::run(&mut kv, &env2, |t| t.create_sequence(&spec).map(|_| ())) {
        Ok(_) => return Err(PgError::internal("duplicate sequence accepted")),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate.code(), SqlState::DUPLICATE_TABLE.code());
    Ok(())
}

#[test]
fn create_sequence_if_not_exists_skips_with_notice() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ns = public_ns(&env)?;
    let owner = env.current_user();
    let (_, env2) = testing::run(&mut kv, &env, |t| t.create_sequence(&create_spec(ns, owner, "s1", false)).map(|_| ()))?;
    let mut skipped: Option<Oid> = Some(0);
    let (res, _) = testing::run(&mut kv, &env2, |t| {
        skipped = t.create_sequence(&create_spec(ns, owner, "s1", true))?;
        Ok(())
    })?;
    assert_eq!(skipped, None);
    assert!(!res.outcome.notices.is_empty());
    Ok(())
}

#[test]
fn alter_restart_queues_restart_follow_up() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let ns = public_ns(&env)?;
    let mut created: Option<Oid> = None;
    let spec = create_spec(ns, env.current_user(), "s1", false);
    let (_, env2) = testing::run(&mut kv, &env, |t| {
        created = t.create_sequence(&spec)?;
        Ok(())
    })?;
    let oid = created.ok_or_else(|| PgError::internal("no sequence oid returned"))?;
    let o = SequenceOptions { restart: Some(None), ..opts() };
    let (res, _) = testing::run(&mut kv, &env2, |t| t.alter_sequence(oid, &o, None))?;
    assert!(res.outcome.follow_ups.contains(&FollowUp::RestartSequence { sequence: oid, value: 1 }));
    Ok(())
}
