# Amendment: ICU collations

Replaces `pgarbor-types-icu-collation-match`.

## The library

`pgarbor-types` depends on `icu_collator` and `icu_locale_core` (ICU4X, pure Rust, CLDR data compiled in).
Before anything was built on it, its order was compared with the oracle (ICU 153.128) for 594 strings (Latin
with accents and case, digits, punctuation, Greek, Cyrillic, Arabic, Hebrew, Thai, Hangul, kana, Han, emoji,
combining marks) in 18 locales: `und`, `de`, `de-u-co-phonebk`, `sv`, `en-u-kn`, `und-u-ks-level1`,
`und-u-ks-level2`, `da`, `es-u-co-trad`, `ja`, `zh`, `ko`, `tr`, `lt`, `cs`, `en-u-kf-upper`,
`und-u-ka-shifted`, `fr-CA`.

- The 528 strings outside the two classes below had the same order in every locale.
- Han characters without a tailoring: ICU4X sorts them by code point, PostgreSQL by radical and stroke.
- Combining marks in non-canonical order (`a` U+0301 U+0327): ICU4X always normalizes, PostgreSQL does not.
- ICU4X's sort keys agreed with its own comparison for every pair, and none contained a zero byte.

The two classes are a known difference, not an error at run time. Settings ICU4X cannot honor (`kr`, `kb`,
`vt`, ...) are 0A000 (SQL-14), as is case mapping of non-ASCII text in `el`, `hy` and `lt`.

## Contract changes

- `pgarbor-types`: `TypeEnv::text_order()` says how text compares (`TextOrder`: code points, an ICU
  collation, or undetermined, which is 42P22 when it matters). `text::collate::with_collation` runs a closure
  in an environment with another order, so everything that compares through the environment (arrays, ranges,
  `cmp_datums`, hashing, key encoding) follows. `TypeEnv::open_collation(oid)` opens a collation.
  `KeyColumn::collation` puts a text key in the order of an ICU collation: its sort key, then the text itself
  when the collation is deterministic.
- `pgarbor-sql`: `BoundExpr::collation` (PG `exprCollation`), `OpRef::collation` (the input collation) and
  `SetOpBody::collations` are 0 for every collation in code point order. `binder/collation.rs` assigns them to
  a bound statement like PG `parse_collate.c`, and `FuncCallExpr::input_collation` where it was 0. They take no
  part in the equality of expressions. `OpExpr::explicit_collation` is gone.
  `AlterAction::DatabaseRefreshCollation` is new.
- `pgarbor-plan`: `IndexKeyRef::collation`, `DistinctNode::collations`, `SetOpNode::collations`,
  `CteBodyPlan::Recursive::collations`. A sort satisfies another only under the same collation
  (`SortKeySpec::orders`).
- `pgarbor-catalog`: `IndexKey::entry_collation` is the ICU collation the entries of a key are in.
  It is 0 for code point order. Catalogs written before it read as 0, which is the order their entries are in:
  such an index still serves equality under a deterministic collation, and REINDEX
  (`CatalogTxn::refresh_entry_order`) gives it the order of its collation. ALTER COLUMN TYPE with a new
  collation emits `DropRelationData` and `BuildIndex` for the indexes whose order changes.
  `CatalogTxn::refresh_database_collation` is new.

## Custom rules

ICU4X cannot tailor at run time. `text::tailoring` is a layer over the plain sort keys: each tailored string is
replaced by text that already sorts in the wanted place, and the tertiary level is written by the layer.
17 rule sets were compared with the oracle over 1260 random strings each and gave the same order. As in
PostgreSQL, rules make a collation lose the `-u-` settings of its locale.

0A000 (CAT-EXT-04): settings in brackets, `[before n]`, special positions, prefixes (`|`), expansions (`/`),
`<<<<`, two positions that differ only by case or accents, a position that contains a tailored string, and
locales whose own order is not the root one or that select another with `co`.

## Still 0A000

User-defined functions and operators with ICU collations, ICU collations in partition keys (SQL-14),
nondeterministic collations in indexes other than btree (SQL-32), `initcap` of anything but ASCII words.
