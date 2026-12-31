//! Missing-RTE and fuzzy missing-column diagnostics (split from `scope_resolve.rs`).
use super::*;

/// PG `errorMissingRTE`: a table name that exists but is not visible here is 42P01 "invalid
/// reference"; otherwise "missing FROM-clause entry".
pub(in crate::binder::scope) fn error_missing_rte(b: &Binder, schema: Option<&str>, name: &str, pos: Option<u32>) -> PgError {
    // An unqualified name is a WITH query first.
    let with = if schema.is_none() { super::super::super::cte::visible_cte(b, name) } else { None };
    let oid = if with.is_none() { named_relation(b, schema, name) } else { None };
    let is_named = |up: usize, entry: &RangeEntry| match (&entry.kind, with) {
        (RangeKind::Cte { cte_index, levels_up, .. }, Some((frame, index))) => {
            *cte_index as usize == index && frame + up + *levels_up as usize + 1 == b.cte_frames.len()
        }
        _ => oid.is_some() && entry.relation_oid() == oid,
    };
    // The first entry, innermost level first, that is this relation or has its name.
    let found = b.scopes.iter().enumerate().rev().find_map(|(level, scope)| {
        let up = b.scopes.len() - 1 - level;
        let at = scope.range_table.iter().position(|entry| entry.alias == name || is_named(up, entry))?;
        Some((level, at as u32 + 1, &scope.range_table[at].alias))
    });
    let Some((level, rt, alias)) = found else { return diag::missing_from_entry(name, pos) };
    // The relation is in FROM under an alias (`FROM colref AS c ... colref.y`).
    let sees_alias = || match find_rel_item(b, None, alias, None) {
        Ok(Some((l, item))) => l == level && b.scopes[l].namespace[item].rt_index == Some(rt),
        _ => false,
    };
    if alias != name && sees_alias() {
        return diag::invalid_from_reference_alias(name, alias, pos);
    }
    if blocked_by_join(b, name) {
        return lateral_join_reference(name, pos);
    }
    let error = diag::invalid_from_reference(name, alias, pos);
    if lateral_hint_applies(b, alias) {
        error.with_hint("To reference that table, you must mark this subquery with LATERAL.")
    } else {
        error
    }
}

/// Is `alias` on the left of a RIGHT or FULL join whose LATERAL right side is being bound?
fn blocked_by_join(b: &Binder, alias: &str) -> bool {
    b.lateral_join_blocked.iter().any(|&(level, index)| {
        b.scopes
            .get(level)
            .and_then(|scope| scope.namespace.get(index))
            .is_some_and(|item| item.alias.as_deref() == Some(alias))
    })
}

/// PG `check_lateral_ref_ok`.
fn lateral_join_reference(table: &str, pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::INVALID_COLUMN_REFERENCE, format!("invalid reference to FROM-clause entry for table \"{table}\""))
            .with_detail("The combining JOIN type must be INNER or LEFT for a LATERAL reference."),
        pos,
    )
}

fn lateral_hint_applies(b: &Binder, alias: &str) -> bool {
    for (level, scope) in b.scopes.iter().enumerate().rev() {
        let mut matches =
            scope.namespace.iter().enumerate().filter(|(_, item)| item.rel_visible && item.alias.as_deref() == Some(alias));
        if let Some((index, item)) = matches.next() {
            return lateral_hidden(item)
                && matches.next().is_none()
                && b.lateral_hint_items.contains(&(level, index));
        }
    }
    false
}

/// Levenshtein distance over characters (PG `varstr_levenshtein` with unit costs).
pub(in crate::binder::scope) fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Like PG `varstr_levenshtein_less_equal`: the exact distance when it is `<= max`, else `max + 1`.
fn levenshtein_le(a: &str, b: &str, max: usize) -> usize {
    let d = levenshtein(a, b);
    if d > max {
        max + 1
    } else {
        d
    }
}

/// PG `FuzzyAttrMatchState`: the best (and second best) "did you mean" candidates, plus exact
/// matches in relations that are not visible from this part of the query.
struct FuzzyState {
    distance: usize,
    first: Option<(String, String)>,
    second: Option<(String, String)>,
    exact1: Option<(String, String)>,
    exact2: Option<(String, String)>,
}

impl FuzzyState {
    fn new() -> FuzzyState {
        FuzzyState { distance: MAX_FUZZY_DISTANCE + 1, first: None, second: None, exact1: None, exact2: None }
    }
}

/// PG `updateFuzzyAttrMatchState`.
fn update_fuzzy(st: &mut FuzzyState, penalty: usize, alias: &str, actual: &str, target: &str) {
    if penalty > st.distance {
        return;
    }
    // Dropped columns have no name and are never suggested.
    if actual.is_empty() {
        return;
    }
    let matchlen = target.len();
    let max_d = st.distance + 1 - penalty;
    let mut column_distance = levenshtein_le(actual, target, max_d);
    // More than half the characters differ: not a sensible suggestion.
    if column_distance > matchlen / 2 {
        return;
    }
    column_distance += penalty;
    if column_distance < st.distance {
        st.distance = column_distance;
        st.first = Some((alias.to_string(), actual.to_string()));
        st.second = None;
    } else if column_distance == st.distance {
        if st.second.is_some() {
            // Too many matches at this distance: drop them, keep the distance.
            st.first = None;
            st.second = None;
        } else if st.first.is_some() {
            st.second = Some((alias.to_string(), actual.to_string()));
        }
    }
}

/// PG `searchRangeTableForCol`, over every range entry of every open level.
fn fuzzy_search(b: &Binder, qualifier: Option<&str>, name: &str) -> FuzzyState {
    let mut st = FuzzyState::new();
    for scope in b.scopes.iter().rev() {
        for rte in &scope.range_table {
            if matches!(rte.kind, RangeKind::Relation { pseudo: Some(PseudoRelation::Old | PseudoRelation::New), .. }) {
                // PG has no range entry for them.
                continue;
            }
            let penalty = match qualifier {
                Some(q) => levenshtein_le(q, &rte.alias, MAX_FUZZY_DISTANCE + 1),
                None => 0,
            };
            let mut exact = false;
            for col in &rte.columns {
                if col.dropped {
                    continue;
                }
                if col.name == name {
                    exact = true;
                }
                update_fuzzy(&mut st, penalty, &rte.alias, &col.name, name);
            }
            // A table has its system columns too.
            exact |= system_attnum(name).is_some() && matches!(rte.kind, RangeKind::Relation { pseudo: None, .. });
            if exact && penalty == 0 {
                let entry = (rte.alias.clone(), name.to_string());
                if st.exact1.is_none() {
                    st.exact1 = Some(entry);
                } else {
                    st.exact2 = Some(entry);
                }
            }
        }
    }
    st
}

/// PG `errorMissingColumn` for an unqualified name, as an inference element of ON CONFLICT reports it.
pub(in crate::binder) fn missing_unqualified_column(b: &Binder, name: &str, pos: Option<u32>) -> PgError {
    error_missing_column(b, None, name, pos)
}

/// PG `errorMissingColumn`: 42703 with the DETAIL/HINT PG would print.
pub(in crate::binder::scope) fn error_missing_column(b: &Binder, qualifier: Option<&str>, name: &str, pos: Option<u32>) -> PgError {
    let st = fuzzy_search(b, qualifier, name);
    if let Some((alias, _)) = st.exact1.as_ref().filter(|(alias, _)| qualifier.is_none() && blocked_by_join(b, alias)) {
        return lateral_join_reference(alias, pos);
    }
    let base = diag::undefined_column(qualifier, name, pos);
    if let Some((alias, _)) = &st.exact1 {
        return if st.exact2.is_some() {
            let e = base.with_detail(format!(
                "There are columns named \"{name}\", but they are in tables that cannot be referenced from this part of the query."
            ));
            if qualifier.is_none() {
                e.with_hint("Try using a table-qualified name.")
            } else {
                e
            }
        } else {
            let e = base.with_detail(format!(
                "There is a column named \"{name}\" in table \"{alias}\", but it cannot be referenced from this part of the query."
            ));
            // PG gives this hint only where the qualified name would do.
            let hidden = b.scopes.iter().flat_map(|sc| &sc.namespace).any(|item| item.alias.as_deref() == Some(alias) && lateral_hidden(item));
            if qualifier.is_none() && lateral_hint_applies(b, alias) {
                e.with_hint("To reference that column, you must mark this subquery with LATERAL.")
            } else if qualifier.is_none() && !hidden {
                e.with_hint("To reference that column, you must use a table-qualified name.")
            } else {
                e
            }
        };
    }
    match (&st.first, &st.second) {
        (None, _) => base,
        (Some((a, c)), None) => base.with_hint(format!("Perhaps you meant to reference the column \"{a}.{c}\".")),
        (Some((a1, c1)), Some((a2, c2))) => base.with_hint(format!(
            "Perhaps you meant to reference the column \"{a1}.{c1}\" or the column \"{a2}.{c2}\"."
        )),
    }
}
