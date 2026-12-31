//! Candidate selection heuristics (`func_select_candidate`) for `resolve::func`.
use super::{too_many_args, FUNC_MAX_ARGS};
use crate::catalog_data::CastContext;
use crate::context::TypeEnv;
use crate::oids;
use crate::registry;
use crate::resolve::coerce;
use pgarbor_common::{Oid, Result};

/// Keep only the candidates with the highest score; if every score is equal all are kept (PG's "keep
/// all if none match" falls out of seeding with the first candidate).
fn keep_best<F: Fn(&[Oid]) -> usize>(idx: &[usize], cands: &[Vec<Oid>], score: F) -> Vec<usize> {
    let mut best = 0usize;
    let mut kept: Vec<usize> = Vec::new();
    for &i in idx {
        let n = score(&cands[i]);
        if kept.is_empty() || n > best {
            best = n;
            kept.clear();
            kept.push(i);
        } else if n == best {
            kept.push(i);
        }
    }
    kept
}

/// PG `IsPreferredType(category, type)` (category 0 = TYPCATEGORY_INVALID matches any category).
fn is_preferred_in(env: &dyn TypeEnv, category: u8, t: Oid) -> bool {
    match env.type_info(t) {
        Some(ti) => (category == 0 || category == ti.category) && ti.preferred,
        None => false,
    }
}

fn category_preferred(env: &dyn TypeEnv, t: Oid) -> (u8, bool) {
    match env.type_info(t) {
        Some(ti) => (ti.category, ti.preferred),
        None => (b'X', false),
    }
}

/// PG `func_select_candidate` over already-coercible candidates (exposed for operator resolution).
/// Returns indexes of surviving candidates (exactly one on success; on failure the set that was left
/// when the heuristics ran out, which has more than one member).
// CONTRACT
pub fn select_candidate(env: &dyn TypeEnv, input_types: &[Oid], candidate_arg_types: &[Vec<Oid>]) -> Result<Vec<usize>> {
    let nargs = input_types.len();
    if nargs > FUNC_MAX_ARGS {
        return Err(too_many_args());
    }
    let at = |c: &[Oid], i: usize| c.get(i).copied().unwrap_or(0);
    // Domains are reduced to their base types.
    let mut base: Vec<Oid> = input_types
        .iter()
        .map(|t| if *t == oids::UNKNOWN { oids::UNKNOWN } else { registry::base_type(env, *t) })
        .collect();
    let nunknowns = base.iter().filter(|t| **t == oids::UNKNOWN).count();
    let mut cur: Vec<usize> = (0..candidate_arg_types.len()).collect();
    if cur.len() <= 1 {
        return Ok(cur);
    }

    // (a) most exact matches.
    cur = keep_best(&cur, candidate_arg_types, |c| {
        (0..nargs).filter(|i| base[*i] != oids::UNKNOWN && at(c, *i) == base[*i]).count()
    });
    if cur.len() == 1 {
        return Ok(cur);
    }

    // (b) exact matches or preferred types of the input's category.
    let cats: Vec<u8> = base.iter().map(|t| registry::type_category(env, *t)).collect();
    cur = keep_best(&cur, candidate_arg_types, |c| {
        (0..nargs)
            .filter(|i| base[*i] != oids::UNKNOWN && (at(c, *i) == base[*i] || is_preferred_in(env, cats[*i], at(c, *i))))
            .count()
    });
    if cur.len() == 1 {
        return Ok(cur);
    }

    if nunknowns == 0 {
        return Ok(cur);
    }

    // (c) assign categories to unknown inputs.
    let mut slot_category = vec![0u8; nargs];
    let mut slot_pref = vec![false; nargs];
    let mut resolved = true;
    for i in 0..nargs {
        if base[i] != oids::UNKNOWN {
            continue;
        }
        let mut have_conflict = false;
        for &ci in &cur {
            let (cat, pref) = category_preferred(env, at(&candidate_arg_types[ci], i));
            if slot_category[i] == 0 {
                slot_category[i] = cat;
                slot_pref[i] = pref;
            } else if cat == slot_category[i] {
                slot_pref[i] |= pref;
            } else if cat == b'S' {
                slot_category[i] = cat;
                slot_pref[i] = pref;
            } else {
                have_conflict = true;
            }
        }
        if have_conflict && slot_category[i] != b'S' {
            resolved = false;
            break;
        }
    }
    if resolved {
        let kept: Vec<usize> = cur
            .iter()
            .copied()
            .filter(|ci| {
                (0..nargs).all(|i| {
                    if base[i] != oids::UNKNOWN {
                        return true;
                    }
                    let (cat, pref) = category_preferred(env, at(&candidate_arg_types[*ci], i));
                    cat == slot_category[i] && !(slot_pref[i] && !pref)
                })
            })
            .collect();
        if !kept.is_empty() {
            cur = kept;
        }
        if cur.len() == 1 {
            return Ok(cur);
        }
    }

    // (e) last gasp: all known inputs share one type; assume the unknowns are that type too.
    if nunknowns < nargs {
        let mut known = oids::UNKNOWN;
        for t in &base {
            if *t == oids::UNKNOWN {
                continue;
            }
            if known == oids::UNKNOWN {
                known = *t;
            } else if known != *t {
                known = oids::UNKNOWN;
                break;
            }
        }
        if known != oids::UNKNOWN {
            for t in base.iter_mut() {
                *t = known;
            }
            let mut found: Vec<usize> = Vec::new();
            for &ci in &cur {
                if coerce::can_coerce_type(env, &base, &candidate_arg_types[ci], CastContext::Implicit)? {
                    found.push(ci);
                    if found.len() > 1 {
                        break;
                    }
                }
            }
            if found.len() == 1 {
                return Ok(found);
            }
        }
    }
    Ok(cur)
}
