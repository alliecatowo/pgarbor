//! Extended statistics (PG `extended_stats.c`, `mvdistinct.c`, `dependencies.c`, `mcv.c`): what several
//! columns or expressions of a table say about each other.
use std::cmp::Ordering;

use pgarbor_catalog::model::stats::{DependencyItem, McvItem, NDistinctItem};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Result;
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::physical::value_size;
use pgarbor_types::compare::try_sort_by;
use pgarbor_types::{Datum, TypeEnv, TypeId};

use super::column::WIDTH_THRESHOLD;

/// One dimension: a column, or an expression (numbered -1, -2, ...), with its value in every sampled row.
pub struct Dimension {
    pub attr: i16,
    pub ty: TypeId,
    pub values: Vec<Datum>,
}

/// Rows sorted by some dimensions, cut into groups of equal keys. NULLs are equal to each other.
struct Groups {
    rows: Vec<usize>,
    /// Start of each group in `rows`.
    starts: Vec<usize>,
}

impl Groups {
    fn new(env: &CatalogEnv, dims: &[&Dimension], rows: Vec<usize>) -> Result<Groups> {
        let mut rows = rows;
        try_sort_by(&mut rows, |a, b| compare_rows(env, dims, *a, *b))?;
        let mut starts = Vec::new();
        for i in 0..rows.len() {
            if i == 0 || compare_rows(env, dims, rows[i - 1], rows[i])? != Ordering::Equal {
                starts.push(i);
            }
        }
        Ok(Groups { rows, starts })
    }

    fn iter(&self) -> impl Iterator<Item = &[usize]> {
        let ends = self.starts.iter().skip(1).copied().chain(std::iter::once(self.rows.len()));
        self.starts.iter().copied().zip(ends).map(|(from, to)| &self.rows[from..to])
    }
}

fn compare_rows(env: &CatalogEnv, dims: &[&Dimension], a: usize, b: usize) -> Result<Ordering> {
    for d in dims {
        let o = cmp_datums(env, d.ty, &d.values[a], &d.values[b])?;
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    Ok(Ordering::Equal)
}

/// All `k`-element subsets of `0..n` in lexicographic order.
fn combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    let mut pick: Vec<usize> = (0..k).collect();
    if k == 0 || k > n {
        return out;
    }
    loop {
        out.push(pick.clone());
        let Some(i) = (0..k).rev().find(|&i| pick[i] < n - k + i) else { return out };
        pick[i] += 1;
        for j in i + 1..k {
            pick[j] = pick[j - 1] + 1;
        }
    }
}

/// Estimated number of distinct value combinations, for every subset of at least two dimensions.
pub fn ndistinct(env: &CatalogEnv, dims: &[Dimension], total_rows: f64) -> Result<Vec<NDistinctItem>> {
    let rows = dims.first().map_or(0, |d| d.values.len());
    let mut out = Vec::new();
    for k in 2..=dims.len() {
        for pick in combinations(dims.len(), k) {
            let chosen: Vec<&Dimension> = pick.iter().map(|&i| &dims[i]).collect();
            let groups = Groups::new(env, &chosen, (0..rows).collect())?;
            let distinct = groups.starts.len() as f64;
            let once = groups.iter().filter(|g| g.len() == 1).count() as f64;
            let n = rows as f64;
            let estimate = n * distinct / ((n - once) + once * n / total_rows);
            out.push(NDistinctItem {
                attrs: chosen.iter().map(|d| d.attr).collect(),
                ndistinct: (estimate.max(distinct).min(total_rows) + 0.5).floor(),
            });
        }
    }
    Ok(out)
}

/// Functional dependencies: for every subset and every choice of the determined dimension, the share of
/// rows whose determining values go with a single determined value. Dependencies of degree 0 are left out.
pub fn dependencies(env: &CatalogEnv, dims: &[Dimension]) -> Result<Vec<DependencyItem>> {
    let rows = dims.first().map_or(0, |d| d.values.len());
    let mut out = Vec::new();
    for k in 2..=dims.len() {
        for determining in combinations(dims.len(), k - 1) {
            for determined in (0..dims.len()).filter(|i| !determining.contains(i)) {
                let from: Vec<&Dimension> = determining.iter().map(|&i| &dims[i]).collect();
                let to = [&dims[determined]];
                let mut supporting = 0;
                for group in Groups::new(env, &from, (0..rows).collect())?.iter() {
                    let mut consistent = true;
                    for row in &group[1..] {
                        if compare_rows(env, &to, group[0], *row)? != Ordering::Equal {
                            consistent = false;
                            break;
                        }
                    }
                    if consistent {
                        supporting += group.len();
                    }
                }
                if supporting > 0 {
                    out.push(DependencyItem {
                        attrs: determining.iter().chain([&determined]).map(|&i| dims[i].attr).collect(),
                        degree: supporting as f64 / rows as f64,
                    });
                }
            }
        }
    }
    Ok(out)
}

/// The most common combinations over all dimensions, at most `target`; `None` when none is common enough.
pub fn mcv(env: &CatalogEnv, dims: &[Dimension], target: usize, total_rows: f64) -> Result<Option<Vec<McvItem>>> {
    let all = dims.first().map_or(0, |d| d.values.len());
    let mut rows = Vec::with_capacity(all);
    'rows: for row in 0..all {
        for d in dims {
            let v = &d.values[row];
            let varlena = env.type_info(d.ty.oid).is_some_and(|i| i.len < 0);
            if varlena && !v.is_null() && value_size(env, d.ty.oid, v)? > WIDTH_THRESHOLD {
                continue 'rows;
            }
        }
        rows.push(row);
    }
    let every: Vec<&Dimension> = dims.iter().collect();
    let sorted = Groups::new(env, &every, rows.clone())?;
    let mut groups: Vec<(usize, usize)> = sorted.iter().map(|g| (g[0], g.len())).collect();
    sort_like_postgres(&mut groups, &|a, b| b.1.cmp(&a.1));

    // Fewer occurrences than this do not tell the frequency well enough (at most 20 % relative error).
    let n = all as f64;
    let minimum = {
        let denominator = total_rows - n + 0.04 * n * (total_rows - 1.0);
        if denominator == 0.0 { 0.0 } else { n * (total_rows - n) / denominator }
    };
    let keep = groups.iter().take(target).take_while(|g| g.1 as f64 >= minimum).count();
    if keep == 0 {
        return Ok(None);
    }
    groups.truncate(keep);

    // The frequency that independent dimensions would give, from each value's own frequency.
    let mut base = vec![1.0f64; keep];
    for d in dims {
        let own = Groups::new(env, &[d], rows.clone())?;
        for (item, freq) in groups.iter().zip(base.iter_mut()) {
            let value = &d.values[item.0];
            let mut failed = None;
            let at = own.starts.partition_point(|&s| {
                match cmp_datums(env, d.ty, &d.values[own.rows[s]], value) {
                    Ok(o) => o == Ordering::Less,
                    Err(e) => {
                        failed.get_or_insert(e);
                        false
                    }
                }
            });
            if let Some(e) = failed {
                return Err(e);
            }
            let end = own.starts.get(at + 1).copied().unwrap_or(own.rows.len());
            *freq *= (end - own.starts[at]) as f64 / n;
        }
    }
    Ok(Some(
        groups
            .iter()
            .zip(base)
            .map(|(&(row, count), base_frequency)| McvItem {
                values: dims.iter().map(|d| d.values[row].clone()).collect(),
                frequency: count as f64 / n,
                base_frequency,
            })
            .collect(),
    ))
}

/// Sorts with the quicksort of Bentley and McIlroy ("Engineering a Sort Function", 1993) with a check for
/// sorted input first, which is what PostgreSQL's `qsort` is. The sort is not stable, and the order it
/// leaves equally frequent combinations in is visible in `pg_mcv_list_items`.
fn sort_like_postgres<T>(v: &mut [T], cmp: &dyn Fn(&T, &T) -> Ordering) {
    let n = v.len();
    if v.windows(2).all(|w| cmp(&w[0], &w[1]) != Ordering::Greater) {
        return;
    }
    if n < 7 {
        for i in 1..n {
            let mut j = i;
            while j > 0 && cmp(&v[j - 1], &v[j]) == Ordering::Greater {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
        return;
    }
    // Pivot: the middle element, the median of three, or the median of three medians.
    let median = |v: &[T], a: usize, b: usize, c: usize| {
        if cmp(&v[a], &v[b]) == Ordering::Less {
            if cmp(&v[b], &v[c]) == Ordering::Less {
                b
            } else if cmp(&v[a], &v[c]) == Ordering::Less {
                c
            } else {
                a
            }
        } else if cmp(&v[b], &v[c]) == Ordering::Greater {
            b
        } else if cmp(&v[a], &v[c]) == Ordering::Less {
            a
        } else {
            c
        }
    };
    let mut pivot = n / 2;
    if n > 7 {
        let (mut low, mut high) = (0, n - 1);
        if n > 40 {
            let d = n / 8;
            low = median(v, low, low + d, low + 2 * d);
            pivot = median(v, pivot - d, pivot, pivot + d);
            high = median(v, high - 2 * d, high - d, high);
        }
        pivot = median(v, low, pivot, high);
    }
    v.swap(0, pivot);
    // Split into equal | less | greater | equal, scanning from both ends.
    let (mut equal_low, mut low) = (1, 1);
    let (mut high, mut equal_high) = (n, n);
    loop {
        while low < high {
            match cmp(&v[low], &v[0]) {
                Ordering::Greater => break,
                Ordering::Equal => {
                    v.swap(equal_low, low);
                    equal_low += 1;
                }
                Ordering::Less => {}
            }
            low += 1;
        }
        while low < high {
            match cmp(&v[high - 1], &v[0]) {
                Ordering::Less => break,
                Ordering::Equal => {
                    equal_high -= 1;
                    v.swap(high - 1, equal_high);
                }
                Ordering::Greater => {}
            }
            high -= 1;
        }
        if low >= high {
            break;
        }
        v.swap(low, high - 1);
        low += 1;
        high -= 1;
    }
    // Move the equal elements from both ends to the middle.
    let (less, greater) = (low - equal_low, equal_high - high);
    let m = equal_low.min(less);
    for i in 0..m {
        v.swap(i, low - m + i);
    }
    let m = greater.min(n - equal_high);
    for i in 0..m {
        v.swap(low + i, n - m + i);
    }
    sort_like_postgres(&mut v[..less], cmp);
    sort_like_postgres(&mut v[n - greater..], cmp);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> CatalogEnv {
        pgarbor_catalog::testing::bootstrapped().expect("bootstrap").1
    }

    fn dim(attr: i16, values: impl Iterator<Item = Option<i32>>) -> Dimension {
        Dimension { attr, ty: TypeId::INT4, values: values.map(|v| v.map_or(Datum::Null, Datum::Int4)).collect() }
    }

    #[test]
    fn combinations_are_lexicographic() {
        assert_eq!(combinations(3, 2), vec![vec![0, 1], vec![0, 2], vec![1, 2]]);
        assert_eq!(combinations(3, 3), vec![vec![0, 1, 2]]);
        assert!(combinations(2, 3).is_empty());
    }

    #[test]
    fn dependent_columns() {
        // a = i % 4 determines b = a / 2; b does not determine a.
        let dims = [dim(1, (0..40).map(|i| Some(i % 4))), dim(2, (0..40).map(|i| Some(i % 4 / 2)))];
        let nd = ndistinct(&env(), &dims, 40.0).expect("ndistinct");
        assert_eq!(nd, vec![NDistinctItem { attrs: vec![1, 2], ndistinct: 4.0 }]);
        let deps = dependencies(&env(), &dims).expect("dependencies");
        assert_eq!(deps, vec![DependencyItem { attrs: vec![1, 2], degree: 1.0 }]);
    }

    #[test]
    fn common_combinations_with_nulls() {
        let dims = [
            dim(1, [Some(1), Some(1), None, Some(2), Some(1)].into_iter()),
            dim(2, [Some(5), Some(5), None, Some(5), Some(6)].into_iter()),
        ];
        let items = mcv(&env(), &dims, 100, 5.0).expect("mcv").expect("items");
        let shown: Vec<(&[Datum], f64)> = items.iter().map(|i| (i.values.as_slice(), i.frequency)).collect();
        assert_eq!(shown[0], (&[Datum::Int4(1), Datum::Int4(5)][..], 0.4));
        assert!((items[0].base_frequency - 0.6 * 0.6).abs() < 1e-12);
        assert_eq!(shown[1].0, &[Datum::Int4(1), Datum::Int4(6)]);
        assert_eq!(shown[3].0, &[Datum::Null, Datum::Null]);
        assert_eq!(mcv(&env(), &dims, 2, 5.0).expect("mcv").expect("items").len(), 2);
    }

    #[test]
    fn the_unstable_sort_sorts() {
        for n in [0usize, 1, 6, 7, 8, 41, 500] {
            let mut v: Vec<(usize, usize)> = (0..n).map(|i| (i, i * 7919 % 13)).collect();
            sort_like_postgres(&mut v, &|a, b| b.1.cmp(&a.1));
            assert!(v.windows(2).all(|w| w[0].1 >= w[1].1), "{n} items");
            v.sort_unstable();
            assert!(v.iter().enumerate().all(|(i, x)| x.0 == i), "{n} items are kept");
        }
    }
}
