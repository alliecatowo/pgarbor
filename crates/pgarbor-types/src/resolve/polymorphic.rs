//! Polymorphic type resolution (TYPE-12). Lease TYP-57 (sonnet).
//!
//! PG18 reference: `src/backend/parser/parse_coerce.c` — `check_generic_type_consistency`,
//! `enforce_generic_type_consistency`, `resolve_polymorphic_argtypes`,
//! `check_valid_polymorphic_signature`; docs "38.2.5 Polymorphic Types".
//!
//! Families: (1) `anyelement`, `anyarray`, `anynonarray`, `anyenum`, `anyrange`, `anymultirange` must all
//! resolve to ONE element type T (anyarray = T[]); (2) `anycompatible`, `anycompatiblearray`,
//! `anycompatiblenonarray`, `anycompatiblerange`, `anycompatiblemultirange` resolve to the common type of
//! their inputs (`coerce::select_common_type`, context = function name), e.g. `array_append(array[1], 1.5)`
//! → numeric[] result `{1,1.5}` (oracle).
//! Rules: unknown inputs at polymorphic positions do not determine T (if nothing determines T for an
//! `anyelement` family, assume `text` when all such inputs are unknown — PG resolves unknown → text);
//! anynonarray rejects arrays; anyenum requires an enum; a domain over an array counts as its base array.
//! During function resolution an inconsistent candidate is simply NOT a candidate (`check_*` returns
//! false), so the user-visible error is the resolver's 42883 (oracle: `array_append(array[1], 'x'::text)`
//! → `function array_append(integer[], text) does not exist`; `array_cat(array[1], 2)` →
//! `function array_cat(integer[], integer) does not exist`). Unknown literals adopt the resolved type:
//! `array_append(array[1], 'x')` → 22P02 `invalid input syntax for type integer: "x"`; all-unknown
//! inputs resolve to text: `pg_typeof(array_append(null, null))` = `text[]`, `array_append(null, 1)` →
//! `integer[]`. `enforce_generic_type_consistency` (called after selection) raises 42804
//! `arguments declared "anyelement" are not all alike` with DETAIL `integer versus text`, or
//! `argument declared anyarray is not an array but type integer`, only for direct callers
//! (e.g. operator/aggregate paths that skip candidate filtering).
use crate::catalog_data::CastContext;
use crate::context::TypeEnv;
use crate::names::display_name;
use crate::oids;
use crate::registry::{array_type_of, base_type, element_type_of, is_array_type, is_polymorphic};
use crate::resolve::coerce::{can_coerce_type, select_common_type};
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// Outcome of matching declared polymorphic positions against actual types. An OID of 0 means the
/// inputs did not determine that type.
#[derive(Default)]
struct Resolution {
    /// Any family-1 (`any...`) polymorphic declared type appeared.
    have1: bool,
    simple: Family,
    /// Any family-2 (`anycompatible...`) polymorphic declared type appeared.
    have2: bool,
    compatible: Family,
}

/// The types one family of polymorphic names stands for.
#[derive(Default)]
struct Family {
    elem: Oid,
    array: Oid,
    range: Oid,
    multirange: Oid,
    /// Some input was the declared pseudo-type itself (PG `allow_poly`).
    pseudo_input: bool,
}

fn declared_name(d: Oid) -> &'static str {
    match d {
        oids::ANYELEMENT => "anyelement",
        oids::ANYARRAY => "anyarray",
        oids::ANYNONARRAY => "anynonarray",
        oids::ANYENUM => "anyenum",
        oids::ANYRANGE => "anyrange",
        oids::ANYMULTIRANGE => "anymultirange",
        oids::ANYCOMPATIBLE => "anycompatible",
        oids::ANYCOMPATIBLEARRAY => "anycompatiblearray",
        oids::ANYCOMPATIBLENONARRAY => "anycompatiblenonarray",
        oids::ANYCOMPATIBLERANGE => "anycompatiblerange",
        oids::ANYCOMPATIBLEMULTIRANGE => "anycompatiblemultirange",
        _ => "any",
    }
}

fn is_compatible_family(d: Oid) -> bool {
    matches!(
        d,
        oids::ANYCOMPATIBLE
            | oids::ANYCOMPATIBLEARRAY
            | oids::ANYCOMPATIBLENONARRAY
            | oids::ANYCOMPATIBLERANGE
            | oids::ANYCOMPATIBLEMULTIRANGE
    )
}

fn mismatch(msg: String) -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, msg)
}

/// 42804 for a range type that the inputs do not name: an element type may have several range types.
fn undetermined_range(d: Oid) -> PgError {
    mismatch(format!(
        "could not determine polymorphic type {} because input has type unknown",
        declared_name(d)
    ))
}

fn inconsistent(a: Oid, b: Oid) -> PgError {
    mismatch(format!(
        "argument declared {} is not consistent with argument declared {}",
        declared_name(a),
        declared_name(b)
    ))
}

fn not_a(env: &dyn TypeEnv, d: Oid, what: &str, t: Oid) -> PgError {
    mismatch(format!("argument declared {} is not {what} but type {}", declared_name(d), display_name(env, t)))
}

/// Record that a position declared `d` has type `a`; every such position must agree.
fn agree(env: &dyn TypeEnv, slot: &mut Oid, a: Oid, d: Oid) -> Result<()> {
    if *slot != 0 && *slot != a {
        return Err(mismatch(format!("arguments declared \"{}\" are not all alike", declared_name(d)))
            .with_detail(format!("{} versus {}", display_name(env, *slot), display_name(env, a))));
    }
    *slot = a;
    Ok(())
}

impl Family {
    /// Deduce the range type from the multirange type or the reverse, then return the range's
    /// element type when there is a range. `range_d`/`multirange_d` are the declared names.
    fn reconcile_ranges(&mut self, env: &dyn TypeEnv, range_d: Oid, multirange_d: Oid) -> Result<Option<Oid>> {
        if self.multirange != 0 {
            let of = env
                .range_of_multirange(self.multirange)
                .ok_or_else(|| not_a(env, multirange_d, "a multirange type", self.multirange))?;
            if self.range != 0 && self.range != of {
                return Err(inconsistent(multirange_d, range_d)
                    .with_detail(format!("{} versus {}", display_name(env, self.multirange), display_name(env, self.range))));
            }
            self.range = of;
        }
        if self.range == 0 {
            return Ok(None);
        }
        let info = env.range_info(self.range).ok_or_else(|| not_a(env, range_d, "a range type", self.range))?;
        self.multirange = info.multirange;
        Ok(Some(info.subtype))
    }
}

fn no_array_type(env: &dyn TypeEnv, t: Oid) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("could not find array type for data type {}", display_name(env, t)))
}

/// Match `actual` against `declared`. `Ok(None)` (non-strict only) = the signature does not accept
/// these inputs.
fn analyze(env: &dyn TypeEnv, actual: &[Oid], declared: &[Oid], strict: bool) -> Result<Option<Resolution>> {
    match resolve(env, actual, declared, strict) {
        Ok(r) => Ok(Some(r)),
        Err(e) if !strict && matches!(e.sqlstate, SqlState::DATATYPE_MISMATCH | SqlState::UNDEFINED_OBJECT) => Ok(None),
        Err(e) => Err(e),
    }
}

fn resolve(env: &dyn TypeEnv, actual: &[Oid], declared: &[Oid], strict: bool) -> Result<Resolution> {
    let mut r = Resolution::default();
    let mut common_inputs: Vec<Oid> = Vec::new();
    for (&a, &d) in actual.iter().zip(declared) {
        if !is_polymorphic(d) {
            continue;
        }
        let family2 = is_compatible_family(d);
        if family2 {
            r.have2 = true;
        } else {
            r.have1 = true;
        }
        if a == oids::UNKNOWN {
            continue;
        }
        // A polymorphic actual type equal to its declared type (PG allow_poly, enforcement only) constrains
        // nothing: it passes through as the same pseudo-type. Candidate matching (PG func_get_detail, which
        // is not strict) compares it like any other type, so `tfp(int[], anyelement)` does not match
        // `tfp(anyarray, anyelement)`.
        if strict && a == d && is_polymorphic(a) {
            if !family2 {
                r.simple.pseudo_input = true;
            }
            continue;
        }
        let base = base_type(env, a);
        match d {
            oids::ANYARRAY => agree(env, &mut r.simple.array, base, d)?,
            oids::ANYRANGE => agree(env, &mut r.simple.range, base, d)?,
            oids::ANYMULTIRANGE => agree(env, &mut r.simple.multirange, base, d)?,
            oids::ANYCOMPATIBLE | oids::ANYCOMPATIBLENONARRAY => common_inputs.push(a),
            oids::ANYCOMPATIBLEARRAY => {
                common_inputs.push(element_type_of(env, base).ok_or_else(|| not_a(env, d, "an array", a))?);
            }
            oids::ANYCOMPATIBLERANGE => agree(env, &mut r.compatible.range, base, d)?,
            oids::ANYCOMPATIBLEMULTIRANGE => agree(env, &mut r.compatible.multirange, base, d)?,
            _ => agree(env, &mut r.simple.elem, a, oids::ANYELEMENT)?,
        }
    }
    if r.have1 {
        resolve_simple(env, &mut r.simple, declared, strict)?;
    }
    if r.have2 {
        resolve_compatible(env, &mut r.compatible, declared, common_inputs)?;
    }
    Ok(r)
}

/// Family 1: the array, range and multirange types must all have the one element type.
fn resolve_simple(env: &dyn TypeEnv, f: &mut Family, declared: &[Oid], strict: bool) -> Result<()> {
    if f.array != 0 {
        let te = element_type_of(env, f.array).ok_or_else(|| not_a(env, oids::ANYARRAY, "an array", f.array))?;
        if f.elem != 0 && f.elem != te {
            return Err(inconsistent(oids::ANYARRAY, oids::ANYELEMENT)
                .with_detail(format!("{} versus {}", display_name(env, f.array), display_name(env, f.elem))));
        }
        f.elem = te;
    }
    if let Some(subtype) = f.reconcile_ranges(env, oids::ANYRANGE, oids::ANYMULTIRANGE)? {
        if f.elem != 0 && f.elem != subtype {
            return Err(inconsistent(oids::ANYRANGE, oids::ANYELEMENT)
                .with_detail(format!("{} versus {}", display_name(env, f.range), display_name(env, f.elem))));
        }
        f.elem = subtype;
    }
    // An unknown argument cannot prove that it is an enum, so such an overload is not a candidate and
    // function resolution reports 42883.
    let anyenum = declared.contains(&oids::ANYENUM);
    if f.elem == 0 && f.pseudo_input {
        // Nothing concrete to deduce from: the family stays polymorphic.
        f.elem = oids::ANYELEMENT;
        f.array = oids::ANYARRAY;
        f.range = oids::ANYRANGE;
        f.multirange = oids::ANYMULTIRANGE;
        return Ok(());
    }
    if f.elem == 0 {
        // Only way to get here: every family 1 input is unknown.
        if strict || anyenum {
            return Err(mismatch("could not determine polymorphic type because input has type unknown".to_string()));
        }
        f.elem = oids::TEXT;
    }
    if declared.contains(&oids::ANYNONARRAY) && is_array_type(env, base_type(env, f.elem)) {
        return Err(mismatch(format!("type matched to anynonarray is an array type: {}", display_name(env, f.elem))));
    }
    if anyenum && !env.type_info(f.elem).is_some_and(|t| t.is_enum()) {
        return Err(mismatch(format!("type matched to anyenum is not an enum type: {}", display_name(env, f.elem))));
    }
    Ok(())
}

/// Family 2: every input must convert to the common type, which a range's element type must equal.
fn resolve_compatible(env: &dyn TypeEnv, f: &mut Family, declared: &[Oid], mut inputs: Vec<Oid>) -> Result<()> {
    let subtype = f.reconcile_ranges(env, oids::ANYCOMPATIBLERANGE, oids::ANYCOMPATIBLEMULTIRANGE)?;
    inputs.extend(subtype);
    f.elem = if inputs.is_empty() { oids::TEXT } else { select_common_type(env, &inputs, "anycompatible")? };
    if !inputs.iter().all(|&t| t == f.elem) {
        for &t in &inputs {
            if !can_coerce_type(env, &[t], &[f.elem], CastContext::Implicit)? {
                return Err(mismatch(
                    "arguments of anycompatible family cannot be cast to a common type".to_string(),
                ));
            }
        }
    }
    if let Some(subtype) = subtype {
        if subtype != f.elem {
            let (d, t) = if declared.contains(&oids::ANYCOMPATIBLERANGE) {
                (oids::ANYCOMPATIBLERANGE, f.range)
            } else {
                (oids::ANYCOMPATIBLEMULTIRANGE, f.multirange)
            };
            return Err(mismatch(format!(
                "{} type {} does not match anycompatible type {}",
                declared_name(d),
                display_name(env, t),
                display_name(env, f.elem)
            )));
        }
    }
    if declared.contains(&oids::ANYCOMPATIBLENONARRAY) && is_array_type(env, base_type(env, f.elem)) {
        return Err(mismatch(format!(
            "type matched to anycompatiblenonarray is an array type: {}",
            display_name(env, f.elem)
        )));
    }
    if declared.contains(&oids::ANYCOMPATIBLEARRAY) && array_type_of(env, f.elem).is_none() {
        return Err(no_array_type(env, f.elem));
    }
    Ok(())
}

/// PG `check_valid_polymorphic_signature`: the error DETAIL when no declared input can determine the
/// polymorphic result type `ret`, else None.
pub fn undetermined_result_detail(ret: Oid, inputs: &[Oid]) -> Option<String> {
    use oids::*;
    let (sources, names): (&[Oid], &str) = match ret {
        ANYRANGE | ANYMULTIRANGE => (&[ANYRANGE, ANYMULTIRANGE], "anyrange or anymultirange"),
        ANYCOMPATIBLERANGE | ANYCOMPATIBLEMULTIRANGE => (
            &[ANYCOMPATIBLERANGE, ANYCOMPATIBLEMULTIRANGE],
            "anycompatiblerange or anycompatiblemultirange",
        ),
        _ if is_compatible_family(ret) => (
            &[
                ANYCOMPATIBLE,
                ANYCOMPATIBLEARRAY,
                ANYCOMPATIBLENONARRAY,
                ANYCOMPATIBLERANGE,
                ANYCOMPATIBLEMULTIRANGE,
            ],
            "anycompatible, anycompatiblearray, anycompatiblenonarray, anycompatiblerange, or anycompatiblemultirange",
        ),
        _ if is_polymorphic(ret) => (
            &[ANYELEMENT, ANYARRAY, ANYNONARRAY, ANYENUM, ANYRANGE, ANYMULTIRANGE],
            "anyelement, anyarray, anynonarray, anyenum, anyrange, or anymultirange",
        ),
        _ => return None,
    };
    if inputs.iter().any(|i| sources.contains(i)) {
        return None;
    }
    Some(format!("A result of type {} requires at least one input of type {names}.", declared_name(ret)))
}

/// Replace one polymorphic type by its resolved type.
fn substitute(env: &dyn TypeEnv, r: &Resolution, d: Oid) -> Result<Oid> {
    if !is_polymorphic(d) {
        return Ok(d);
    }
    let f = if is_compatible_family(d) { &r.compatible } else { &r.simple };
    match d {
        oids::ANYARRAY if f.array != 0 => Ok(f.array),
        oids::ANYARRAY | oids::ANYCOMPATIBLEARRAY => {
            array_type_of(env, f.elem).ok_or_else(|| no_array_type(env, f.elem))
        }
        oids::ANYRANGE | oids::ANYCOMPATIBLERANGE if f.range != 0 => Ok(f.range),
        oids::ANYMULTIRANGE | oids::ANYCOMPATIBLEMULTIRANGE if f.multirange != 0 => Ok(f.multirange),
        oids::ANYRANGE | oids::ANYCOMPATIBLERANGE | oids::ANYMULTIRANGE | oids::ANYCOMPATIBLEMULTIRANGE => {
            Err(undetermined_range(d))
        }
        _ => Ok(f.elem),
    }
}

/// PG `check_generic_type_consistency`: can `actual` inputs satisfy the polymorphic `declared` args?
// CONTRACT
pub fn check_generic_type_consistency(env: &dyn TypeEnv, actual: &[Oid], declared: &[Oid]) -> Result<bool> {
    Ok(analyze(env, actual, declared, false)?.is_some())
}

/// PG `enforce_generic_type_consistency` for a function call (`allow_poly` false): an actual argument
/// of the pseudo-type `anyarray` (a column such as `pg_statistic.stavalues1`) names no element type,
/// so it may match a family-1 `anyarray` parameter only when that is the call's only family-1 parameter
/// and the result type does not need the element type.
pub fn check_pseudo_anyarray_input(actual: &[Oid], declared: &[Oid], ret: Oid) -> Result<()> {
    let family1 = |t: Oid| {
        matches!(t, oids::ANYELEMENT | oids::ANYNONARRAY | oids::ANYENUM | oids::ANYARRAY | oids::ANYRANGE | oids::ANYMULTIRANGE)
    };
    let pseudo_arg = declared.iter().zip(actual).any(|(&d, &a)| d == oids::ANYARRAY && a == oids::ANYARRAY);
    if !pseudo_arg {
        return Ok(());
    }
    let n_poly = declared.iter().filter(|&&d| family1(d)).count();
    if n_poly != 1 || (ret != oids::ANYARRAY && family1(ret)) {
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot determine element type of \"anyarray\" argument"));
    }
    Ok(())
}

/// PG `enforce_generic_type_consistency`: returns (declared args with polymorphics replaced by actual
/// types, resolved return type). `ret` may be non-polymorphic (returned unchanged).
// CONTRACT
pub fn enforce_generic_type_consistency(
    env: &dyn TypeEnv,
    actual: &[Oid],
    declared: &[Oid],
    ret: Oid,
) -> Result<(Vec<Oid>, Oid)> {
    // Fast track (PG `enforce_generic_type_consistency`): no polymorphic declared argument means
    // nothing to resolve, and the declared result type stands even when it is a pseudo-type such as
    // `anyarray` (its input routine then refuses the value when it runs).
    if !declared.iter().any(|&d| is_polymorphic(d)) {
        return Ok((declared.to_vec(), ret));
    }
    let r = analyze(env, actual, declared, true)?
        .ok_or_else(|| PgError::internal("polymorphic resolution failed without an error"))?;
    // Same-pseudo-type positions (allow_poly callers) keep the polymorphic type they were given.
    let same = |j: usize, d: Oid| is_polymorphic(d) && actual.get(j) == Some(&d);
    // Nothing but unknown literals reached the `anycompatible` family: it resolves to text, which
    // gives no range or multirange type to a signature that needs one.
    if !declared.iter().zip(actual).any(|(&d, &a)| is_polymorphic(d) && is_compatible_family(d) && a != oids::UNKNOWN) {
        for (kind, name) in
            [(oids::ANYCOMPATIBLERANGE, "anycompatiblerange"), (oids::ANYCOMPATIBLEMULTIRANGE, "anycompatiblemultirange")]
        {
            if ret == kind || declared.contains(&kind) {
                return Err(mismatch(format!("could not determine polymorphic type {name} because input has type unknown")));
            }
        }
    }
    let mut out = Vec::with_capacity(declared.len());
    for (j, &d) in declared.iter().enumerate() {
        out.push(if same(j, d) {
            d
        } else if is_polymorphic(d) {
            substitute(env, &r, d)?
        } else {
            d
        });
    }
    if let Some(detail) = undetermined_result_detail(ret, declared) {
        let code = SqlState::from_code("42P13").unwrap_or(SqlState::INDETERMINATE_DATATYPE);
        return Err(PgError::new(code, "cannot determine result data type").with_detail(detail));
    }
    if is_polymorphic(ret) && declared.iter().zip(actual).any(|(&d, &a)| d == ret && a == ret) {
        let concrete_family_input = declared.iter().zip(actual).any(|(&d, &a)| {
            is_polymorphic(d) && is_compatible_family(d) == is_compatible_family(ret)
                && !is_polymorphic(a) && a != oids::UNKNOWN
        });
        if !concrete_family_input {
            return Ok((out, ret));
        }
    }
    Ok((out, substitute(env, &r, ret)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::builtin_env;

    #[test]
    fn append_int_int() {
        let env = builtin_env();
        let d = [oids::ANYARRAY, oids::ANYELEMENT];
        let a = [oids::INT4_ARRAY, oids::INT4];
        assert!(check_generic_type_consistency(env, &a, &d).unwrap());
        let (args, ret) = enforce_generic_type_consistency(env, &a, &d, oids::ANYARRAY).unwrap();
        assert_eq!(args, vec![oids::INT4_ARRAY, oids::INT4]);
        assert_eq!(ret, oids::INT4_ARRAY);
    }

    #[test]
    fn anyelement_inconsistent() {
        let env = builtin_env();
        let d = [oids::ANYELEMENT, oids::ANYELEMENT];
        assert!(!check_generic_type_consistency(env, &[oids::INT4, oids::TEXT], &d).unwrap());
        let e = enforce_generic_type_consistency(env, &[oids::INT4, oids::TEXT], &d, oids::ANYELEMENT).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DATATYPE_MISMATCH);
        assert_eq!(e.message, "arguments declared \"anyelement\" are not all alike");
    }

    #[test]
    fn all_unknown_family_one_inputs_are_an_error() {
        // PG enforce_generic_type_consistency: with no non-unknown anyelement/anyarray input the
        // type cannot be determined (42804), unlike anycompatible inputs which fall back to text.
        let env = builtin_env();
        let d = [oids::ANYELEMENT, oids::ANYELEMENT];
        let e = enforce_generic_type_consistency(env, &[oids::UNKNOWN, oids::UNKNOWN], &d, oids::ANYELEMENT).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DATATYPE_MISMATCH);
        assert_eq!(e.message, "could not determine polymorphic type because input has type unknown");
        let d = [oids::ANYARRAY, oids::ANYELEMENT];
        let (_, ret) = enforce_generic_type_consistency(env, &[oids::UNKNOWN, oids::INT4], &d, oids::ANYARRAY).unwrap();
        assert_eq!(ret, oids::INT4_ARRAY);
    }

    #[test]
    fn anynonarray_rejects_array() {
        let env = builtin_env();
        let d = [oids::ANYNONARRAY];
        assert!(!check_generic_type_consistency(env, &[oids::INT4_ARRAY], &d).unwrap());
        assert!(check_generic_type_consistency(env, &[oids::INT4], &d).unwrap());
    }

    #[test]
    fn anyarray_requires_array() {
        let env = builtin_env();
        let d = [oids::ANYARRAY];
        assert!(!check_generic_type_consistency(env, &[oids::INT4], &d).unwrap());
        let e = enforce_generic_type_consistency(env, &[oids::INT4], &d, oids::ANYELEMENT).unwrap_err();
        assert_eq!(e.message, "argument declared anyarray is not an array but type integer");
    }

    #[test]
    fn same_pseudo_type_actuals_pass_through() {
        // Aggregate transition lookup: state anyarray + input anyelement stay polymorphic.
        let env = builtin_env();
        let d = [oids::ANYARRAY, oids::ANYELEMENT];
        let (args, ret) = enforce_generic_type_consistency(env, &d, &d, oids::ANYARRAY).unwrap();
        assert_eq!(args, vec![oids::ANYARRAY, oids::ANYELEMENT]);
        assert_eq!(ret, oids::ANYARRAY);
    }

    #[test]
    fn concrete_input_resolves_result_despite_passthrough_pseudo_input() {
        let env = builtin_env();
        let d = [oids::ANYELEMENT, oids::ANYELEMENT];
        let a = [oids::ANYELEMENT, oids::INT4];
        let (args, ret) = enforce_generic_type_consistency(env, &a, &d, oids::ANYELEMENT).unwrap();
        assert_eq!(args, vec![oids::ANYELEMENT, oids::INT4]);
        assert_eq!(ret, oids::INT4);
    }

    #[test]
    fn anyarray_element_mismatch() {
        let env = builtin_env();
        let d = [oids::ANYARRAY, oids::ANYELEMENT];
        assert!(!check_generic_type_consistency(env, &[oids::INT4_ARRAY, oids::TEXT], &d).unwrap());
    }

    #[test]
    fn anyenum_requires_enum() {
        let env = builtin_env();
        assert!(!check_generic_type_consistency(env, &[oids::INT4], &[oids::ANYENUM]).unwrap());
    }

    #[test]
    fn anyenum_unknown_rejects_candidate_but_strict_enforcement_errors() {
        let env = builtin_env();
        let declared = [oids::ANYENUM];
        let actual = [oids::UNKNOWN];
        assert!(!check_generic_type_consistency(env, &actual, &declared).unwrap());

        let err = enforce_generic_type_consistency(env, &actual, &declared, oids::ANYENUM).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::DATATYPE_MISMATCH);
        assert_eq!(err.message, "could not determine polymorphic type because input has type unknown");
    }

    #[test]
    fn result_without_input_family() {
        let env = builtin_env();
        // PG's fast track: with no polymorphic argument the declared result type is returned unresolved.
        // CREATE FUNCTION is what refuses such a signature (42P13).
        let (args, ret) = enforce_generic_type_consistency(env, &[oids::INT4], &[oids::INT4], oids::ANYELEMENT).unwrap();
        assert_eq!((args, ret), (vec![oids::INT4], oids::ANYELEMENT));
    }

    #[test]
    fn compatible_append_numeric() {
        let env = builtin_env();
        let d = [oids::ANYCOMPATIBLEARRAY, oids::ANYCOMPATIBLE];
        let a = [oids::INT4_ARRAY, oids::NUMERIC];
        assert!(check_generic_type_consistency(env, &a, &d).unwrap());
        let (_, ret) = enforce_generic_type_consistency(env, &a, &d, oids::ANYCOMPATIBLEARRAY).unwrap();
        assert_eq!(ret, oids::NUMERIC_ARRAY);
    }

    #[test]
    fn compatible_unknown_and_mismatch() {
        let env = builtin_env();
        let d = [oids::ANYCOMPATIBLEARRAY, oids::ANYCOMPATIBLE];
        let (_, ret) =
            enforce_generic_type_consistency(env, &[oids::UNKNOWN, oids::UNKNOWN], &d, oids::ANYCOMPATIBLEARRAY)
                .unwrap();
        assert_eq!(ret, oids::TEXT_ARRAY);
        assert!(!check_generic_type_consistency(env, &[oids::INT4_ARRAY, oids::TEXT], &d).unwrap());
    }
}

#[cfg(test)]
mod pseudo_anyarray_tests {
    use super::*;

    #[test]
    fn anyarray_argument_without_element_type_is_refused_unless_it_is_the_only_family_one_input() {
        // f(anyarray) returns anyelement (PG `cannot determine element type of "anyarray" argument`).
        let e = check_pseudo_anyarray_input(&[oids::ANYARRAY], &[oids::ANYARRAY], oids::ANYELEMENT).unwrap_err();
        assert_eq!(e.message, "cannot determine element type of \"anyarray\" argument");
        assert_eq!(e.sqlstate, SqlState::DATATYPE_MISMATCH);
        // f(anyarray, anyelement): two family-one parameters, so the element type is not known.
        let e = check_pseudo_anyarray_input(
            &[oids::ANYARRAY, oids::INT4],
            &[oids::ANYARRAY, oids::ANYELEMENT],
            oids::ANYARRAY,
        )
        .unwrap_err();
        assert_eq!(e.sqlstate, SqlState::DATATYPE_MISMATCH);
        // f(anyarray) returns anyarray: allowed here (the PL/pgSQL body refuses the pseudo-type later).
        assert!(check_pseudo_anyarray_input(&[oids::ANYARRAY], &[oids::ANYARRAY], oids::ANYARRAY).is_ok());
        // A concrete array argument is not a pseudo-type input.
        assert!(check_pseudo_anyarray_input(&[oids::INT4_ARRAY], &[oids::ANYARRAY], oids::ANYELEMENT).is_ok());
    }
}
