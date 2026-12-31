//! Search and posting-list traversal for hash/GIN/GiST/SP-GiST entries, split from `entries.rs`.
use std::ops::Bound;

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{PgError, Result};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{Datum, TypeId};

use super::super::jsonpath::{self, Need};
use super::super::tsquery;
use super::super::{query_get, query_scan, rule, Bitmap, Search, SearchTest};
use super::{
    bounded, column_prefix, element_type, elements, encoded, entry_key, hash_item, hashed_by,
    items_of, json_key, unexpected, Items, ABSENT, EMPTY, PRESENT,
};
use crate::index_key::rowid_of_entry_value;
use crate::rowstore::SCAN_BATCH;
use crate::runtime::Executor;
use crate::tabledesc::IndexDesc;

/// What a condition asks of the items of a row.
#[derive(Debug, PartialEq)]
enum Query {
    /// No row can match.
    Nothing,
    /// Every row with a non-NULL key.
    Everything { recheck: bool },
    /// Rows with at least one of the items.
    Any { items: Items, recheck: bool },
    /// Rows with all of the items.
    All { items: Items, recheck: bool },
    /// Rows with the items a jsonpath or a tsquery requires, to be rechecked.
    Path(Need),
}

/// The items a condition needs (strategy numbers: `pg_amop` of the GIN and hash families).
fn query_of(env: &dyn TypeEnv, rule: KeyRule, ty: TypeId, test: &SearchTest) -> Result<Query> {
    let unknown = || PgError::internal("index search with a condition its operator class does not answer");
    let (strategy, value) = match (rule, test) {
        (KeyRule::Scan, SearchTest::Op(..) | SearchTest::Null(_)) => {
            let item = if matches!(test, SearchTest::Null(true)) { ABSENT } else { PRESENT };
            return Ok(Query::All { items: Items::from([item.to_vec()]), recheck: true });
        }
        (KeyRule::Hash, SearchTest::Op(1, v)) => {
            return Ok(Query::All { items: Items::from([hash_item(env, ty, v)?]), recheck: true });
        }
        (KeyRule::Hash, SearchTest::AnyOf(1, values)) => {
            let items =
                values.iter().filter(|v| !v.is_null()).map(|v| hash_item(env, ty, v)).collect::<Result<Items>>()?;
            return Ok(Query::Any { items, recheck: true });
        }
        (KeyRule::GinArray | KeyRule::GinJsonb | KeyRule::GinJsonbPath | KeyRule::TsVector, SearchTest::Op(s, v)) => {
            (*s, v)
        }
        _ => return Err(unknown()),
    };
    let everything_or = |items: Items, recheck: bool| {
        if items.is_empty() {
            Query::Everything { recheck }
        } else {
            Query::All { items, recheck }
        }
    };
    match (rule, strategy) {
        (KeyRule::GinArray, 1..=4) => {
            let has_null = elements(value)?.iter().any(|e| e.is_null());
            let (mut items, cut) = items_of(env, rule, ty, value)?;
            let null_item = encoded(env, element_type(env, ty)?, &Datum::Null)?;
            Ok(match strategy {
                // `&&`: a NULL element equals nothing.
                1 => {
                    items.remove(&null_item);
                    Query::Any { items, recheck: cut }
                }
                // `@>`: a NULL element is in no array, the empty array is in every one.
                2 if has_null => Query::Nothing,
                2 => everything_or(items, cut),
                // `<@`: a row may have other elements too. The empty array is in every array.
                3 => {
                    items.remove(&null_item);
                    items.insert(EMPTY.to_vec());
                    Query::Any { items, recheck: true }
                }
                // `=`: NULL elements are equal, order and repeats are not in the index.
                _ => {
                    if items.is_empty() {
                        items.insert(EMPTY.to_vec());
                    }
                    Query::All { items, recheck: true }
                }
            })
        }
        // `@@` and `@@@`.
        (KeyRule::TsVector, 1 | 2) => match value {
            Datum::TsQuery(query) => Ok(match &query.root {
                None => Query::Nothing,
                Some(root) => tsquery::need(env, root)?.map_or(Query::Everything { recheck: true }, Query::Path),
            }),
            _ => Err(unexpected("a tsquery")),
        },
        (KeyRule::GinJsonb | KeyRule::GinJsonbPath, 7) => Ok(everything_or(items_of(env, rule, ty, value)?.0, true)),
        (KeyRule::GinJsonb | KeyRule::GinJsonbPath, 15 | 16) => {
            // A jsonpath value is its text.
            let Datum::Text(text) = value else { return Err(unexpected("a jsonpath")) };
            let path = pgarbor_types::jsonpath::parse(text)?;
            let by_path = rule == KeyRule::GinJsonbPath;
            let need = if strategy == 15 {
                jsonpath::exists(env, by_path, &path)?
            } else {
                jsonpath::matches(env, by_path, &path)?
            };
            Ok(need.map_or(Query::Everything { recheck: true }, Query::Path))
        }
        (KeyRule::GinJsonb, 9) => match value {
            Datum::Text(s) => {
                Ok(Query::All { items: Items::from([bounded(json_key(env, s)?)?.0]), recheck: true })
            }
            _ => Err(unexpected("text")),
        },
        (KeyRule::GinJsonb, 10 | 11) => {
            let mut items = Items::new();
            for e in elements(value)? {
                match e {
                    Datum::Null => {}
                    Datum::Text(s) => {
                        items.insert(bounded(json_key(env, s)?)?.0);
                    }
                    _ => return Err(unexpected("text")),
                }
            }
            Ok(if strategy == 10 { Query::Any { items, recheck: true } } else { everything_or(items, true) })
        }
        _ => Err(unknown()),
    }
}

pub(in crate::index_method) fn search(ex: &mut Executor, idx: &IndexDesc, conds: &[Search]) -> Result<Bitmap> {
    let mut found: Option<Bitmap> = None;
    for c in conds {
        if found.as_ref().is_some_and(Bitmap::is_empty) {
            break;
        }
        let mut rule = rule(idx, c.column)?;
        let hashed;
        let mut test = &c.test;
        if rule == KeyRule::HashBy {
            hashed = hash_test(ex, idx, c.column, test)?;
            test = &hashed;
            rule = KeyRule::Hash;
        }
        let rows = match test {
            SearchTest::AnyOf(strategy, values) if rule != KeyRule::Hash => {
                // GiST and SP-GiST read the same entries whatever the value is.
                let values = if rule == KeyRule::Scan { values.get(..1).unwrap_or_default() } else { values };
                let mut any = Bitmap::default();
                for v in values {
                    any = any.union(&search_one(ex, idx, c.column, rule, &SearchTest::Op(*strategy, v.clone()))?);
                }
                any
            }
            test => search_one(ex, idx, c.column, rule, test)?,
        };
        found = Some(match found {
            Some(f) => f.intersect(&rows),
            None => rows,
        });
    }
    let mut bitmap = found.unwrap_or_default();
    if idx.method == IndexMethod::Gin
        && let Some(limit) = ex.cx.se.guc.get("gin_fuzzy_search_limit").and_then(|v| v.parse::<i64>().ok())
        && limit > 0
        && let Ok(cap) = usize::try_from(limit)
    {
        bitmap.truncate_rows(cap);
    }
    Ok(bitmap)
}

/// `test` with each value replaced by its hash ([`hashed_by`]).
fn hash_test(ex: &mut Executor, idx: &IndexDesc, column: usize, test: &SearchTest) -> Result<SearchTest> {
    Ok(match test {
        SearchTest::Op(strategy, v) => SearchTest::Op(*strategy, hashed_by(ex, idx, column, v)?),
        SearchTest::AnyOf(strategy, values) => {
            let mut hashes = Vec::with_capacity(values.len());
            for v in values.iter().filter(|v| !v.is_null()) {
                hashes.push(hashed_by(ex, idx, column, v)?);
            }
            SearchTest::AnyOf(*strategy, hashes)
        }
        SearchTest::Null(null) => SearchTest::Null(*null),
    })
}

/// Rows whose key passes one condition with a single value (or `= ANY` on a hash index).
fn search_one(ex: &mut Executor, idx: &IndexDesc, column: usize, rule: KeyRule, test: &SearchTest) -> Result<Bitmap> {
    let ty = match self::rule(idx, column)? {
        KeyRule::HashBy => TypeId::INT4,
        _ => idx.key_cols.get(column).map(|k| k.ty).ok_or_else(|| {
            PgError::internal(format!("index \"{}\" has no key column {column}", idx.name))
        })?,
    };
    let query = query_of(&ex.cx.se.env, rule, ty, test)?;
    let prefix = column_prefix(idx, column)?;
    Ok(match query {
        Query::Nothing => Bitmap::default(),
        Query::Everything { recheck } => {
            // Entries are in item order here, so a row comes up once per item.
            let mut ids = Posting::open(ex, prefix)?.rest(ex)?;
            ids.sort_unstable();
            Bitmap::from_sorted(ids, recheck)
        }
        Query::Any { items, recheck } => {
            let mut ids = Vec::new();
            for item in &items {
                ids.append(&mut Posting::open(ex, [prefix.as_slice(), item].concat())?.rest(ex)?);
            }
            ids.sort_unstable();
            Bitmap::from_sorted(ids, recheck)
        }
        Query::All { items, recheck } => Bitmap::from_sorted(rows_with_all(ex, &prefix, &items)?, recheck),
        Query::Path(need) => rows_with(ex, &prefix, &need)?,
    })
}

/// Rows with the items `need` asks for, all to be rechecked.
fn rows_with(ex: &mut Executor, prefix: &[u8], need: &Need) -> Result<Bitmap> {
    match need {
        Need::Item(item) => {
            let ids = Posting::open(ex, [prefix, item.as_slice()].concat())?.rest(ex)?;
            Ok(Bitmap::from_sorted(ids, true))
        }
        Need::Prefix(item) => {
            // The entries of one item after another, so a row can come up several times.
            let mut ids = Posting::open(ex, [prefix, item.as_slice()].concat())?.rest(ex)?;
            ids.sort_unstable();
            ids.dedup();
            Ok(Bitmap::from_sorted(ids, true))
        }
        Need::Any(parts) => parts.iter().try_fold(Bitmap::default(), |all, p| Ok(all.union(&rows_with(ex, prefix, p)?))),
        Need::All(parts) => {
            let items: Items = parts.iter().filter_map(|p| if let Need::Item(i) = p { Some(i.clone()) } else { None }).collect();
            let mut found = match items.is_empty() {
                true => None,
                false => Some(Bitmap::from_sorted(rows_with_all(ex, prefix, &items)?, true)),
            };
            for p in parts.iter().filter(|p| !matches!(p, Need::Item(_))) {
                if found.as_ref().is_some_and(Bitmap::is_empty) {
                    break;
                }
                let rows = rows_with(ex, prefix, p)?;
                found = Some(found.map_or_else(|| rows.clone(), |f| f.intersect(&rows)));
            }
            Ok(found.unwrap_or_default())
        }
    }
}

/// Rowids that have every item, ascending. Starts from an item with few rows and looks the others up
/// row by row; reads the lists side by side when every item is common.
fn rows_with_all(ex: &mut Executor, prefix: &[u8], items: &Items) -> Result<Vec<u64>> {
    let mut lists = Vec::with_capacity(items.len());
    for item in items {
        lists.push((item, Posting::open(ex, [prefix, item.as_slice()].concat())?));
    }
    lists.sort_by_key(|(_, p)| (!p.done, p.rows.len()));
    let mut lists = lists.into_iter();
    let Some((_, first)) = lists.next() else { return Ok(Vec::new()) };
    let probe = first.done;
    let mut ids = first.rest(ex)?;
    for (item, list) in lists {
        if ids.is_empty() {
            break;
        }
        if probe {
            let mut kept = Vec::with_capacity(ids.len());
            for id in ids {
                if query_get(ex, &entry_key(prefix, item, id))?.is_some() {
                    kept.push(id);
                }
            }
            ids = kept;
        } else {
            let other = list.rest(ex)?;
            let mut at = 0;
            ids.retain(|id| {
                while other.get(at).is_some_and(|o| o < id) {
                    at += 1;
                }
                other.get(at) == Some(id)
            });
        }
    }
    Ok(ids)
}

/// Rowids of the entries under a key prefix, read in batches.
struct Posting {
    prefix: Vec<u8>,
    rows: Vec<u64>,
    last_key: Option<Vec<u8>>,
    /// `rows` holds the whole list.
    done: bool,
}

impl Posting {
    /// Read the first batch.
    fn open(ex: &Executor, prefix: Vec<u8>) -> Result<Posting> {
        let mut p = Posting { prefix, rows: Vec::new(), last_key: None, done: false };
        p.read(ex)?;
        Ok(p)
    }

    fn read(&mut self, ex: &Executor) -> Result<()> {
        ex.check_interrupts()?;
        let upper = prefix_upper_bound(&self.prefix);
        let batch = query_scan(
            ex,
            self.last_key.as_deref().map_or(Bound::Included(self.prefix.as_slice()), Bound::Excluded),
            upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
            SCAN_BATCH,
        )?;
        self.done = batch.len() < SCAN_BATCH;
        for (_, v) in &batch {
            self.rows.push(rowid_of_entry_value(v)?);
        }
        self.last_key = batch.into_iter().last().map(|(k, _)| k);
        Ok(())
    }

    /// The whole list.
    fn rest(mut self, ex: &Executor) -> Result<Vec<u64>> {
        while !self.done {
            self.read(ex)?;
        }
        Ok(self.rows)
    }
}
