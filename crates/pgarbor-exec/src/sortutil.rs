//! Row/key comparison and sorting helpers shared by Sort, Aggregate (ORDER BY inside aggregates),
//! Window, MergeJoin, SetOp and DISTINCT (lease EXE-22).
//!
//! * [`SortKeyRt`]: a resolved sort key: expression (already executable), type, direction, nulls
//!   placement and the optional `USING` operator. Built from `SortKeySpec` by [`SortKeyRt::from_spec`].
//! * [`compare_keys`]: lexicographic comparison of two evaluated key vectors. For each key:
//!   `using_op == None` -> `compare::cmp_sort(env, ty, a, b, descending, nulls_first)`; with `USING <op>`
//!   ordering by the operator: the operator must be a btree `<` (ascending semantics: `a < b` => Less) or
//!   `>` (descending semantics: `a > b` => Less); evaluate `op(a, b)` via `eval_call::call_operator`
//!   (NULL handling still by `nulls_first`); equal = neither `op(a,b)` nor `op(b,a)`. Text
//!   is compared under the collation of the key expression.
//! * [`sort_rows`]: sort `rows` in place with keys evaluated ONCE per row (decorate-sort-undecorate:
//!   evaluate `keys[i].expr` over each row up front), with rows of equal keys in the order PostgreSQL's
//!   own sort leaves them ([`tuple_sort`]). Errors from comparisons propagate.
//! * [`TopN`]: bounded collection for `Sort { limit: Some(n) }`: keeps the best `n` rows by the keys
//!   (the bounded heap of `tuplesort.c`), `into_sorted()` returns them ordered; `n == 0` keeps nothing.
//! * [`row_key_bytes`]: `keycodec::encode_key_vec` over selected slots of a row with ascending
//!   NULLS-equal semantics: equal SQL values (NULL = NULL) <=> equal bytes; used as hash keys by
//!   DISTINCT, set operations, aggregation, hash join.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::SortKeySpec;
use pgarbor_sql::ir::{BoundExpr, OpRef};
use pgarbor_types::compare::cmp_sort;
use pgarbor_types::keycodec::{encode_key_vec, KeyColumn};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeId};
use std::cmp::Ordering;

use crate::eval::eval;
use crate::eval_call::call_operator;
use crate::runtime::{Executor, Row};

/// A resolved sort key (module docs).
// CONTRACT
#[derive(Clone, Debug)]
pub struct SortKeyRt {
    pub expr: BoundExpr,
    pub ty: TypeId,
    pub descending: bool,
    pub nulls_first: bool,
    pub using_op: Option<OpRef>,
    /// `BoundExpr::collation` of `expr`.
    pub collation: Oid,
}

impl SortKeyRt {
    pub fn from_spec(spec: &SortKeySpec) -> SortKeyRt {
        SortKeyRt {
            expr: spec.expr.clone(),
            ty: spec.expr.ty,
            descending: spec.descending,
            nulls_first: spec.nulls_first,
            // A `USING` operator compares under the collation of the key.
            using_op: spec.using_op.clone().map(|op| OpRef { collation: spec.expr.collation, ..op }),
            collation: spec.expr.collation,
        }
    }
}

/// A key vector paired with its row, the unit that sorting moves around.
type KeyedRow = (Vec<Datum>, Row);

/// Evaluate `op(a, b)` and report whether it is TRUE (NULL counts as not true).
fn operator_is_true(ex: &mut Executor, op: &OpRef, ty: TypeId, a: &Datum, b: &Datum) -> Result<bool> {
    let args = [a.clone(), b.clone()];
    let v = call_operator(ex, op, &args, &[ty, ty], TypeId::BOOL)?;
    Ok(v.as_bool() == Some(true))
}

/// One key compared with a `USING` operator. NULLs are placed by `nulls_first` before the operator is
/// consulted; `DESC` is implied by the operator itself (`>`), so `descending` is not read here.
fn using_compare(ex: &mut Executor, op: &OpRef, ty: TypeId, a: &Datum, b: &Datum, nulls_first: bool) -> Result<Ordering> {
    match (a.is_null(), b.is_null()) {
        (true, true) => return Ok(Ordering::Equal),
        (true, false) => return Ok(if nulls_first { Ordering::Less } else { Ordering::Greater }),
        (false, true) => return Ok(if nulls_first { Ordering::Greater } else { Ordering::Less }),
        (false, false) => {}
    }
    if operator_is_true(ex, op, ty, a, b)? {
        return Ok(Ordering::Less);
    }
    if operator_is_true(ex, op, ty, b, a)? {
        return Ok(Ordering::Greater);
    }
    Ok(Ordering::Equal)
}

/// Compare two evaluated key vectors (`a.len() == b.len() == keys.len()`).
pub fn compare_keys(ex: &mut Executor, keys: &[SortKeyRt], a: &[Datum], b: &[Datum]) -> Result<Ordering> {
    for (i, key) in keys.iter().enumerate() {
        let (x, y) = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => (x, y),
            _ => return Err(PgError::internal("sort key vectors have different lengths")),
        };
        let ord = match &key.using_op {
            None => with_collation(&ex.se().env, key.collation, |env| {
                cmp_sort(env, key.ty, x, y, key.descending, key.nulls_first)
            })?,
            Some(op) => {
                using_compare(ex, op, key.ty, x, y, key.nulls_first)?
            }
        };
        if ord != Ordering::Equal {
            return Ok(ord);
        }
    }
    Ok(Ordering::Equal)
}

/// Evaluate all sort keys of one row (`eval` of each `keys[i].expr` over `row`).
pub fn eval_keys(ex: &mut Executor, keys: &[SortKeyRt], row: &[Datum]) -> Result<Vec<Datum>> {
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        out.push(eval(ex, &key.expr, row)?);
    }
    Ok(out)
}

/// The middle one of three positions by value; which one it is when values are equal matters.
fn median_of_three<T>(items: &[T], at: [usize; 3], cmp: &mut impl FnMut(&T, &T) -> Result<Ordering>) -> Result<usize> {
    let [a, b, c] = at;
    Ok(if cmp(&items[a], &items[b])?.is_lt() {
        if cmp(&items[b], &items[c])?.is_lt() {
            b
        } else if cmp(&items[a], &items[c])?.is_lt() {
            c
        } else {
            a
        }
    } else if cmp(&items[b], &items[c])?.is_gt() {
        b
    } else if cmp(&items[a], &items[c])?.is_lt() {
        a
    } else {
        c
    })
}

/// Swap the `n` items from `a` on with those from `b` on, first with first.
fn swap_ranges<T>(items: &mut [T], a: usize, b: usize, n: usize) {
    for i in 0..n {
        items.swap(a + i, b + i);
    }
}

/// Sort in memory the way PostgreSQL's `tuplesort.c` does. SQL leaves the order of rows with equal keys
/// open, but a user sees it (`ORDER BY` a column that repeats, `row_number()`, the frame of `ROWS`), so
/// the sort takes the same steps as the quicksort of Bentley and McIlroy in `sort_template.h`:
/// insertion sort below 7 items, nothing to do for sorted input, the pivot a median of 3 (of 9 above 40
/// items), a partition in three parts. It is not stable. An order that contradicts itself gives some
/// order; an error of the comparison ends the sort with the items in an unspecified order.
pub(crate) fn tuple_sort<T>(items: &mut [T], cmp: &mut impl FnMut(&T, &T) -> Result<Ordering>) -> Result<()> {
    let mut rest = items;
    loop {
        let n = rest.len();
        if n < 7 {
            for i in 1..n {
                let mut at = i;
                while at > 0 && cmp(&rest[at - 1], &rest[at])?.is_gt() {
                    rest.swap(at, at - 1);
                    at -= 1;
                }
            }
            return Ok(());
        }
        let mut sorted = true;
        for i in 1..n {
            if cmp(&rest[i - 1], &rest[i])?.is_gt() {
                sorted = false;
                break;
            }
        }
        if sorted {
            return Ok(());
        }
        let mut pivot = n / 2;
        if n > 7 {
            let (mut low, mut high) = (0, n - 1);
            if n > 40 {
                let d = n / 8;
                low = median_of_three(rest, [low, low + d, low + 2 * d], cmp)?;
                pivot = median_of_three(rest, [pivot - d, pivot, pivot + d], cmp)?;
                high = median_of_three(rest, [high - 2 * d, high - d, high], cmp)?;
            }
            pivot = median_of_three(rest, [low, pivot, high], cmp)?;
        }
        rest.swap(0, pivot);
        // Items equal to the pivot gather at both ends: `..equal_low` and `equal_high..`. `low..high` is
        // what is not looked at yet.
        let (mut equal_low, mut low) = (1, 1);
        let (mut high, mut equal_high) = (n, n);
        loop {
            while low < high {
                match cmp(&rest[low], &rest[0])? {
                    Ordering::Greater => break,
                    Ordering::Equal => {
                        rest.swap(equal_low, low);
                        equal_low += 1;
                    }
                    Ordering::Less => {}
                }
                low += 1;
            }
            while low < high {
                match cmp(&rest[high - 1], &rest[0])? {
                    Ordering::Less => break,
                    Ordering::Equal => {
                        rest.swap(high - 1, equal_high - 1);
                        equal_high -= 1;
                    }
                    Ordering::Greater => {}
                }
                high -= 1;
            }
            if low >= high {
                break;
            }
            rest.swap(low, high - 1);
            low += 1;
            high -= 1;
        }
        let (less, greater) = (low - equal_low, equal_high - high);
        let moved = equal_low.min(less);
        swap_ranges(rest, 0, low - moved, moved);
        let moved = greater.min(n - equal_high);
        swap_ranges(rest, low, n - moved, moved);
        // The shorter part recurses, so the stack stays shallow.
        let (front, back) = rest.split_at_mut(n - greater);
        let front = &mut front[..less];
        let (short, long) = if less <= greater { (front, back) } else { (back, front) };
        tuple_sort(short, cmp)?;
        rest = long;
    }
}

/// [`tuple_sort`] of rows with their keys.
pub(crate) fn sort_pairs<R>(ex: &mut Executor, keys: &[SortKeyRt], pairs: &mut [(Vec<Datum>, R)]) -> Result<()> {
    let mut ticks = 0;
    tuple_sort(pairs, &mut |x: &(Vec<Datum>, R), y: &(Vec<Datum>, R)| {
        ex.tick(&mut ticks)?;
        compare_keys(&mut *ex, keys, &x.0, &y.0)
    })
}

/// In-memory sort (module docs). Keys are evaluated once per row; on error `rows` is left
/// holding the same rows (in unspecified order).
pub fn sort_rows(ex: &mut Executor, keys: &[SortKeyRt], rows: &mut Vec<Row>) -> Result<()> {
    let mut key_vectors: Vec<Vec<Datum>> = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        key_vectors.push(eval_keys(&mut *ex, keys, row)?);
    }
    let taken = std::mem::take(rows);
    let mut pairs: Vec<KeyedRow> = key_vectors.into_iter().zip(taken).collect();
    let result = sort_pairs(ex, keys, &mut pairs);
    rows.extend(pairs.into_iter().map(|(_, row)| row));
    result
}

/// Bounded best-N collector (module docs).
// CONTRACT
#[derive(Debug)]
pub struct TopN {
    pub limit: usize,
    /// `(evaluated key vector, row)` kept so far (unordered until `into_sorted`).
    pub items: Vec<(Vec<Datum>, Row)>,
    /// `items` holds `limit` rows as a heap with the last of them in key order at the root.
    heap: bool,
}

impl TopN {
    pub fn new(limit: usize) -> TopN {
        TopN { limit, items: Vec::new(), heap: false }
    }

    /// Offer a row with its evaluated keys. As in `tuplesort.c` (the order of rows with equal keys
    /// depends on it) the rows are only collected until there are more than `2 * limit`; from then on a
    /// heap keeps the best `limit`.
    pub fn push(&mut self, ex: &mut Executor, keys: &[SortKeyRt], key_values: Vec<Datum>, row: Row) -> Result<()> {
        if self.limit == 0 {
            return Ok(());
        }
        if self.heap {
            return self.offer(ex, keys, (key_values, row));
        }
        self.items.push((key_values, row));
        if self.items.len() > self.limit.saturating_mul(2) {
            let all = std::mem::take(&mut self.items);
            self.heap = true;
            for item in all {
                self.offer(ex, keys, item)?;
            }
        }
        Ok(())
    }

    /// Put a row into the heap, in the place of the last one when it is full.
    fn offer(&mut self, ex: &mut Executor, keys: &[SortKeyRt], item: KeyedRow) -> Result<()> {
        if self.items.len() < self.limit {
            let mut at = self.items.len();
            self.items.push(item);
            while at > 0 {
                let parent = (at - 1) / 2;
                if compare_keys(ex, keys, &self.items[at].0, &self.items[parent].0)?.is_le() {
                    break;
                }
                self.items.swap(at, parent);
                at = parent;
            }
            return Ok(());
        }
        if compare_keys(ex, keys, &item.0, &self.items[0].0)?.is_lt() {
            self.items[0] = item;
            sift_down(ex, keys, &mut self.items)?;
        }
        Ok(())
    }

    /// The kept rows ordered by the keys.
    pub fn into_sorted(self, ex: &mut Executor, keys: &[SortKeyRt]) -> Result<Vec<Row>> {
        let mut items = self.items;
        if self.heap {
            for end in (1..items.len()).rev() {
                items.swap(0, end);
                sift_down(ex, keys, &mut items[..end])?;
            }
        } else {
            sort_pairs(ex, keys, &mut items)?;
            items.truncate(self.limit);
        }
        Ok(items.into_iter().map(|(_, row)| row).collect())
    }
}

/// Move the root of a heap (see [`TopN`]) down to its place.
fn sift_down(ex: &mut Executor, keys: &[SortKeyRt], heap: &mut [KeyedRow]) -> Result<()> {
    let mut at = 0;
    loop {
        let mut child = 2 * at + 1;
        if child >= heap.len() {
            return Ok(());
        }
        if child + 1 < heap.len() && compare_keys(ex, keys, &heap[child].0, &heap[child + 1].0)?.is_lt() {
            child += 1;
        }
        if compare_keys(ex, keys, &heap[at].0, &heap[child].0)?.is_ge() {
            return Ok(());
        }
        heap.swap(at, child);
        at = child;
    }
}

/// Memcomparable equality key over the given slots of `row` (module docs). `types[i]` is the type of
/// slot `slots[i]`, `collations[i]` its collation (none given = code point order).
pub fn row_key_bytes(ex: &Executor, types: &[TypeId], collations: &[Oid], slots: &[usize], row: &[Datum]) -> Result<Vec<u8>> {
    if types.len() != slots.len() {
        return Err(PgError::internal("row key: types and slots have different lengths"));
    }
    let mut cols = Vec::with_capacity(types.len());
    let mut values = Vec::with_capacity(slots.len());
    let collations = collations.iter().copied().chain(std::iter::repeat(0));
    for ((ty, slot), collation) in types.iter().zip(slots.iter()).zip(collations) {
        let value = match row.get(*slot) {
            Some(v) => v.clone(),
            None => return Err(PgError::internal("row key: slot index out of range")),
        };
        cols.push(KeyColumn::asc(*ty).collated(collation));
        values.push(value);
    }
    encode_key_vec(&ex.se().env, &cols, &values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::numeric::io::parse_numeric;
    use std::cell::Cell;

    fn key(ty: TypeId, descending: bool, nulls_first: bool) -> SortKeyRt {
        SortKeyRt { expr: BoundExpr::constant(Datum::Null, ty), ty, descending, nulls_first, using_op: None, collation: 0 }
    }

    /// Runs `f` with a real executor over an empty in-memory catalog and transaction.
    fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = MemTxn::new();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    /// Keyed rows whose row payload is `[value, arrival index]`.
    fn keyed(values: &[Datum]) -> Vec<KeyedRow> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| (vec![v.clone()], vec![v.clone(), Datum::Int4(i as i32)]))
            .collect()
    }

    fn tags(pairs: &[KeyedRow]) -> Vec<i32> {
        pairs
            .iter()
            .map(|(_, row)| match row[1] {
                Datum::Int4(t) => t,
                _ => -1,
            })
            .collect()
    }

    #[test]
    fn int_sort_directions_and_nulls() -> Result<()> {
        let values = [Datum::Int4(3), Datum::Null, Datum::Int4(1), Datum::Int4(3), Datum::Int4(2)];
        let cases = [
            (false, false, vec![2, 4, 0, 3, 1]),
            (true, true, vec![1, 0, 3, 4, 2]),
            (true, false, vec![0, 3, 4, 2, 1]),
        ];
        with_executor(|ex| {
            for (descending, nulls_first, expected) in cases.iter() {
                let keys = vec![key(TypeId::INT4, *descending, *nulls_first)];
                let mut pairs = keyed(&values);
                sort_pairs(ex, &keys, &mut pairs)?;
                assert_eq!(tags(&pairs), *expected);
            }
            Ok(())
        })
    }

    #[test]
    fn text_sort_uses_code_point_order() -> Result<()> {
        let values = [Datum::Text("b".into()), Datum::Text("a".into()), Datum::Text("B".into()), Datum::Null];
        let keys = vec![key(TypeId::TEXT, false, false)];
        with_executor(|ex| {
            let mut pairs = keyed(&values);
            sort_pairs(ex, &keys, &mut pairs)?;
            assert_eq!(tags(&pairs), vec![2, 1, 0, 3]);
            Ok(())
        })
    }

    #[test]
    fn sort_is_stable_for_equal_keys() -> Result<()> {
        let values = [Datum::Int4(7), Datum::Int4(7), Datum::Int4(7)];
        let keys = vec![key(TypeId::INT4, false, false)];
        with_executor(|ex| {
            let mut pairs = keyed(&values);
            sort_pairs(ex, &keys, &mut pairs)?;
            assert_eq!(tags(&pairs), vec![0, 1, 2]);
            Ok(())
        })
    }

    const EQUAL_KEYS: &[(i32, i32, &[i32])] = &[
        (10, 3, &[0, 3, 6, 9, 4, 1, 7, 5, 8, 2]),
        (
            50,
            4,
            &[
                4, 28, 24, 16, 48, 20, 40, 0, 8, 44, 36, 32, 12, 37, 1, 5, 9, 13, 17, 21, 25, 29, 33, 41, 45, 49, 26, 14, 2,
                30, 46, 34, 10, 38, 6, 42, 18, 22, 43, 27, 39, 3, 47, 31, 11, 23, 19, 35, 15, 7,
            ],
        ),
    ];
    const TOP_4: &[i32] = &[0, 6, 3, 9];
    const TOP_5: &[i32] = &[0, 3, 6, 9, 4];

    /// The order PostgreSQL 18.6 gives `SELECT i FROM generate_series(0, n - 1) i ORDER BY i % m`.
    #[test]
    fn equal_keys_come_in_the_order_of_postgresql() -> Result<()> {
        let keys = vec![key(TypeId::INT4, false, false)];
        for (n, m, expected) in EQUAL_KEYS {
            let values: Vec<Datum> = (0..*n).map(|i| Datum::Int4(i % m)).collect();
            with_executor(|ex| {
                let mut pairs = keyed(&values);
                sort_pairs(ex, &keys, &mut pairs)?;
                assert_eq!(tags(&pairs), *expected, "{n} rows");
                Ok(())
            })?;
        }
        Ok(())
    }

    /// `... ORDER BY i % 3 LIMIT 4` of 10 rows goes through the bounded heap, `LIMIT 5` does not.
    #[test]
    fn a_limit_keeps_the_rows_postgresql_keeps() -> Result<()> {
        let keys = vec![key(TypeId::INT4, false, false)];
        for (limit, expected) in [(4, TOP_4), (5, TOP_5)] {
            with_executor(|ex| {
                let mut top = TopN::new(limit);
                for i in 0..10 {
                    top.push(ex, &keys, vec![Datum::Int4(i % 3)], vec![Datum::Int4(i)])?;
                }
                let rows = top.into_sorted(ex, &keys)?;
                assert_eq!(rows, expected.iter().map(|i| vec![Datum::Int4(*i)]).collect::<Vec<Row>>());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn topn_limit_three_of_ten_is_ordered() -> Result<()> {
        let keys = vec![key(TypeId::INT4, false, false)];
        let input = [5, 9, 1, 7, 3, 8, 2, 10, 4, 6];
        with_executor(|ex| {
            let mut top = TopN::new(3);
            for (i, v) in input.iter().enumerate() {
                let row = vec![Datum::Int4(*v), Datum::Int4(i as i32)];
                top.push(ex, &keys, vec![Datum::Int4(*v)], row)?;
            }
            let out = top.into_sorted(ex, &keys)?;
            let got: Vec<i32> = out
                .iter()
                .map(|r| match r[0] {
                    Datum::Int4(v) => v,
                    _ => -1,
                })
                .collect();
            assert_eq!(got, vec![1, 2, 3]);
            Ok(())
        })
    }

    #[test]
    fn topn_zero_keeps_nothing() -> Result<()> {
        let keys = vec![key(TypeId::INT4, false, false)];
        with_executor(|ex| {
            let mut top = TopN::new(0);
            top.push(ex, &keys, vec![Datum::Int4(1)], vec![Datum::Int4(1)])?;
            assert!(top.into_sorted(ex, &keys)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn row_key_bytes_null_and_numeric_scale() -> Result<()> {
        let types = [TypeId::NUMERIC, TypeId::INT4];
        let slots = [0usize, 1usize];
        let a = vec![Datum::Numeric(parse_numeric("1.0")?), Datum::Null];
        let b = vec![Datum::Numeric(parse_numeric("1.00")?), Datum::Null];
        let c = vec![Datum::Numeric(parse_numeric("2")?), Datum::Null];
        with_executor(|ex| {
            let ka = row_key_bytes(ex, &types, &[], &slots, &a)?;
            let kb = row_key_bytes(ex, &types, &[], &slots, &b)?;
            let kc = row_key_bytes(ex, &types, &[], &slots, &c)?;
            assert_eq!(ka, kb);
            assert_ne!(ka, kc);
            Ok(())
        })
    }

}
