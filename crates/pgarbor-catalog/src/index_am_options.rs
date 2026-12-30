//! Operator class parameter definitions and validation (PG `index_opclass_options`).

use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::{builtin_key_rule, builtin_opclass, parse_reloption_int, split_option, KeyRule};
use crate::env::CatalogEnv;
use crate::model::IndexMethod;

/// A parameter of an operator class (its `options` support function).
enum OpclassParam {
    Int(i64, i64),
    Real(f64, f64),
}

const SIGLEN_PARAMS: &[(&str, OpclassParam)] = &[("siglen", OpclassParam::Int(1, 2024))];
const LTREE_SIGLEN_PARAMS: &[(&str, OpclassParam)] = &[("siglen", OpclassParam::Int(4, 2024))];
const NUMRANGES_PARAMS: &[(&str, OpclassParam)] = &[("numranges", OpclassParam::Int(1, 252))];

/// The parameters the operator classes of a rule declare.
fn opclass_params(rule: Option<KeyRule>) -> &'static [(&'static str, OpclassParam)] {
    match rule {
        Some(KeyRule::MinMaxMulti) => &[("values_per_range", OpclassParam::Int(8, 256))],
        Some(KeyRule::Bloom) => &[
            ("n_distinct_per_range", OpclassParam::Real(-1.0, 2147483647.0)),
            ("false_positive_rate", OpclassParam::Real(0.0001, 0.25)),
        ],
        _ => &[],
    }
}

/// The parameters declared by `opclass`, covering built-in BRIN/GiST `tsvector_ops` classes and the
/// 6 PG 18.7 GiST extension operator classes.
fn opclass_params_for(env: &CatalogEnv, opclass: Oid) -> &'static [(&'static str, OpclassParam)] {
    if let Some(row) = builtin_opclass(opclass) {
        if row.method == IndexMethod::Gist.am_oid() && row.name == "tsvector_ops" {
            return SIGLEN_PARAMS;
        }
        return opclass_params(builtin_key_rule(row));
    }
    if let Some(c) = env.snapshot().user_opclass(opclass)
        && c.method == IndexMethod::Gist.am_oid()
    {
        return match c.name.as_str() {
            "gist_ltree_ops" => LTREE_SIGLEN_PARAMS,
            "gist_trgm_ops" | "gist_hstore_ops" | "gist__ltree_ops" | "gist__intbig_ops" => SIGLEN_PARAMS,
            "gist__int_ops" => NUMRANGES_PARAMS,
            _ => &[],
        };
    }
    &[]
}

/// The value of parameter `name` among stored `name=value` options.
pub fn opclass_real(options: &[String], name: &str) -> Option<f64> {
    options.iter().find_map(|o| match split_option(o) {
        (n, Some(v)) if n == name => v.trim().parse().ok(),
        _ => None,
    })
}

/// Check `name=value` parameters given to operator class `opclass` (PG `index_opclass_options`); returns
/// them as they are stored.
pub fn validate_opclass_options(env: &CatalogEnv, opclass: Oid, raw: &[(String, String)]) -> Result<Vec<(String, String)>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let invalid = |m: String| PgError::new(SqlState::INVALID_PARAMETER_VALUE, m);
    let params = opclass_params_for(env, opclass);
    if params.is_empty() {
        let name = builtin_opclass(opclass)
            .map(|r| r.name.to_string())
            .or_else(|| env.snapshot().user_opclass(opclass).map(|c| c.name.clone()))
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for opclass {opclass}")))?;
        return Err(invalid(format!("operator class {name} has no options")));
    }
    let mut seen: Vec<&str> = Vec::new();
    for option in raw {
        let (name, value) = (option.0.as_str(), option.1.as_str());
        let Some((_, param)) = params.iter().find(|(n, _)| *n == name) else {
            return Err(invalid(format!("unrecognized parameter \"{name}\"")));
        };
        if seen.contains(&name) {
            return Err(invalid(format!("parameter \"{name}\" specified more than once")));
        }
        seen.push(name);
        let out_of_bounds = |min: String, max: String| {
            invalid(format!("value {value} out of bounds for option \"{name}\""))
                .with_detail(format!("Valid values are between \"{min}\" and \"{max}\"."))
        };
        match *param {
            OpclassParam::Int(min, max) => {
                let v = parse_reloption_int(value)
                    .ok_or_else(|| invalid(format!("invalid value for integer option \"{name}\": {value}")))?;
                if !(min..=max).contains(&i64::from(v)) {
                    return Err(out_of_bounds(min.to_string(), max.to_string()));
                }
                if name == "siglen"
                    && v % 4 != 0
                    && env.snapshot().user_opclass(opclass).is_some_and(|c| c.name == "gist_ltree_ops")
                {
                    return Err(invalid("siglen value must be a multiple of 4".to_string()));
                }
            }
            OpclassParam::Real(min, max) => {
                let v: f64 = value.trim().parse().ok().filter(|v: &f64| !v.is_nan()).ok_or_else(|| {
                    invalid(format!("invalid value for floating point option \"{name}\": {value}"))
                })?;
                if v < min || v > max {
                    return Err(out_of_bounds(format!("{min:.6}"), format!("{max:.6}")));
                }
            }
        }
    }
    Ok(raw.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin;
    use crate::model::{ExtObject, OpClass};
    use crate::testing;

    fn env_with_gist_opclasses() -> Result<(Vec<(String, Oid)>, CatalogEnv)> {
        let (mut kv, env) = testing::bootstrapped()?;
        let names = [
            "gist_trgm_ops",
            "gist_hstore_ops",
            "gist_ltree_ops",
            "gist__ltree_ops",
            "gist__intbig_ops",
            "gist__int_ops",
            "other_gist_ops",
        ];
        let oids: Vec<(String, Oid)> =
            names.iter().enumerate().map(|(i, n)| ((*n).to_string(), 90001 + i as Oid)).collect();
        let inserted = oids.clone();
        let (_, env) = testing::run(&mut kv, &env, |txn| {
            for (name, oid) in inserted {
                txn.put_ext(ExtObject::OpClass(OpClass {
                    oid,
                    method: IndexMethod::Gist.am_oid(),
                    name,
                    namespace: builtin::PUBLIC_NAMESPACE,
                    owner: 10,
                    family: 0,
                    input_type: 23,
                    is_default: false,
                    key_type: 0,
                }))?;
            }
            Ok(())
        })?;
        Ok((oids, env))
    }

    fn oid_of(oids: &[(String, Oid)], name: &str) -> Oid {
        oids.iter().find(|(n, _)| n == name).map(|(_, o)| *o).expect("opclass oid")
    }

    #[test]
    fn validates_gist_extension_opclasses() -> Result<()> {
        let (oids, env) = env_with_gist_opclasses()?;
        let pair = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];

        for name in ["gist_trgm_ops", "gist_hstore_ops", "gist__ltree_ops", "gist__intbig_ops"] {
            let oid = oid_of(&oids, name);
            assert_eq!(validate_opclass_options(&env, oid, &pair("siglen", "1"))?, pair("siglen", "1"));
            assert_eq!(validate_opclass_options(&env, oid, &pair("siglen", "2024"))?, pair("siglen", "2024"));
            let e = validate_opclass_options(&env, oid, &pair("siglen", "0")).unwrap_err();
            assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
            assert_eq!(e.message, "value 0 out of bounds for option \"siglen\"");
            assert_eq!(e.detail.as_deref(), Some("Valid values are between \"1\" and \"2024\"."));
            let e = validate_opclass_options(&env, oid, &pair("siglen", "2025")).unwrap_err();
            assert_eq!(e.message, "value 2025 out of bounds for option \"siglen\"");
            let e = validate_opclass_options(&env, oid, &pair("siglen", "abc")).unwrap_err();
            assert_eq!(e.message, "invalid value for integer option \"siglen\": abc");
            let e = validate_opclass_options(&env, oid, &pair("foo", "1")).unwrap_err();
            assert_eq!(e.message, "unrecognized parameter \"foo\"");
            let dup = vec![("siglen".to_string(), "8".to_string()), ("siglen".to_string(), "16".to_string())];
            let e = validate_opclass_options(&env, oid, &dup).unwrap_err();
            assert_eq!(e.message, "parameter \"siglen\" specified more than once");
        }

        // PG 18.7 gist_ltree_ops enforces 4..=2024 and multiple-of-4 alignment.
        let ltree_oid = oid_of(&oids, "gist_ltree_ops");
        assert_eq!(validate_opclass_options(&env, ltree_oid, &pair("siglen", "4"))?, pair("siglen", "4"));
        assert_eq!(validate_opclass_options(&env, ltree_oid, &pair("siglen", "2024"))?, pair("siglen", "2024"));
        let e = validate_opclass_options(&env, ltree_oid, &pair("siglen", "3")).unwrap_err();
        assert_eq!(e.message, "value 3 out of bounds for option \"siglen\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"4\" and \"2024\"."));
        let e = validate_opclass_options(&env, ltree_oid, &pair("siglen", "6")).unwrap_err();
        assert_eq!(e.message, "siglen value must be a multiple of 4");

        let int_oid = oid_of(&oids, "gist__int_ops");
        assert_eq!(validate_opclass_options(&env, int_oid, &pair("numranges", "1"))?, pair("numranges", "1"));
        assert_eq!(validate_opclass_options(&env, int_oid, &pair("numranges", "252"))?, pair("numranges", "252"));
        let e = validate_opclass_options(&env, int_oid, &pair("numranges", "253")).unwrap_err();
        assert_eq!(e.message, "value 253 out of bounds for option \"numranges\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"1\" and \"252\"."));
        let e = validate_opclass_options(&env, int_oid, &pair("siglen", "64")).unwrap_err();
        assert_eq!(e.message, "unrecognized parameter \"siglen\"");

        let other_oid = oid_of(&oids, "other_gist_ops");
        let e = validate_opclass_options(&env, other_oid, &pair("siglen", "64")).unwrap_err();
        assert_eq!(e.message, "operator class other_gist_ops has no options");

        // Builtin GiST tsvector_ops accepts siglen, GIN tsvector_ops does not.
        assert_eq!(validate_opclass_options(&env, 10072, &pair("siglen", "64"))?, pair("siglen", "64"));
        let e = validate_opclass_options(&env, 10073, &pair("siglen", "64")).unwrap_err();
        assert_eq!(e.message, "operator class tsvector_ops has no options");
        Ok(())
    }
}
