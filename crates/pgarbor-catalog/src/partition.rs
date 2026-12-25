//! Declarative partitioning metadata: partition bounds (`pg_class.relpartbound`), their canonical
//! text, overlap checks (`partbounds.c` `check_new_partition_bound`) and tuple routing
//! (`execPartition.c` `get_partition_for_tuple`). Amendment pgarbor-catalog-09.
//!
//! A partition stores its bound as TEXT in `Relation::partition_of = Some((parent, text))`, in the
//! form `pg_get_expr(relpartbound, oid)` prints: `FOR VALUES IN ('a', NULL)`,
//! `FOR VALUES FROM (1) TO (MAXVALUE)`, `FOR VALUES WITH (modulus 4, remainder 0)` or `DEFAULT`.
//! Values are the key type's text output (single-quoted unless numeric/boolean), so they can be
//! read back with the type's input function ([`PartitionBound::resolve`]).
//!
//! The partition key (`Relation::partition_key`) lists key column attnums (0 for an expression,
//! consumed in order from `exprs`). Key types come from the columns or `PartitionKey::expr_types`.
use crate::printer::{PrintStyle, TextOwner};
use std::cmp::Ordering;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::context::{IoConfig, IoCtx};
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::names::format_type;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{io, oids, Datum, TypeEnv, TypeId};

use crate::env::CatalogEnv;
use crate::index_am;
use crate::model::{IndexMethod, PartitionKey, Relation};
use crate::snapshot::CatalogSnapshot;

/// PG `HASH_PARTITION_SEED`.
pub const HASH_PARTITION_SEED: u64 = 0x7A5B_2236_7996_DCFD;

/// One value of a range bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeValue {
    MinValue,
    MaxValue,
    /// Text output of the key column type.
    Value(String),
}

/// Error positions of a written bound (1-based character offsets; `None` = unknown).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundPositions {
    /// `FOR` (or `DEFAULT`) keyword.
    pub spec: Option<u32>,
    /// The `IN` / `FROM` / `WITH` keyword after `FOR VALUES`: PG's `PartitionBoundSpec` location,
    /// where a hash bound overlap is reported.
    pub bound_keyword: Option<u32>,
    /// One per list value (after duplicate removal).
    pub list: Vec<Option<u32>>,
    pub lower: Vec<Option<u32>>,
    pub upper: Vec<Option<u32>>,
}

/// A column added to a table, or removed: its position among the columns that are not dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowChange {
    Added,
    Dropped(usize),
}

/// The text of a row of a table that had `columns` columns, as it reads after `change`. An added column is
/// null in it and a dropped one is left out, which PostgreSQL gets by keeping the datum.
fn reshape_row(text: &str, columns: usize, change: RowChange) -> Option<String> {
    let body = text.trim().strip_prefix('(')?.strip_suffix(')')?;
    let mut fields = Vec::with_capacity(columns);
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in body.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                fields.push(body.get(start..i)?);
                start = i + 1;
            }
            _ => {}
        }
    }
    if columns > 0 {
        fields.push(body.get(start..)?);
    }
    if fields.len() != columns {
        return None;
    }
    match change {
        RowChange::Added => fields.push(""),
        RowChange::Dropped(at) if at < fields.len() => {
            fields.remove(at);
        }
        RowChange::Dropped(_) => return None,
    }
    Some(format!("({})", fields.join(",")))
}

/// A partition bound as written/stored (text values).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionBound {
    Default,
    /// `FOR VALUES IN (...)`; `None` = NULL.
    List(Vec<Option<String>>),
    Range { lower: Vec<RangeValue>, upper: Vec<RangeValue> },
    Hash { modulus: u32, remainder: u32 },
}

/// A range value with its datum.
#[derive(Clone, Debug, PartialEq)]
pub enum RangeDatum {
    MinValue,
    MaxValue,
    Value(Datum),
}

/// A bound with values converted to datums of the key types.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolvedBound {
    Default,
    List(Vec<Datum>),
    Range { lower: Vec<RangeDatum>, upper: Vec<RangeDatum> },
    Hash { modulus: u32, remainder: u32 },
}

/// The settings the stored bound values are read and written with.
pub fn io_config() -> IoConfig {
    IoConfig::default()
}

/// True for types whose literals PG prints without quotes in a partition bound.
fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Text of one bound value (PG `get_const_expr` without a type label): only `integer`, `numeric`
/// and `boolean` print bare.
fn value_sql(ty: TypeId, v: &str) -> String {
    let bare = match ty.oid {
        23 | 1700 => v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | 'e' | 'E')),
        // The stored text is the boolean's output form.
        16 => return if v.starts_with('t') { "true" } else { "false" }.to_string(),
        _ => false,
    };
    if bare {
        v.to_string()
    } else {
        quote_literal(v)
    }
}

impl PartitionBound {
    /// Canonical text (`pg_get_expr(relpartbound)` form). `key_types` is the parent's key.
    pub fn to_sql(&self, key_types: &[TypeId]) -> String {
        let ty = |i: usize| key_types.get(i).copied().unwrap_or(TypeId::TEXT);
        match self {
            PartitionBound::Default => "DEFAULT".to_string(),
            PartitionBound::List(vals) => {
                let items: Vec<String> = vals
                    .iter()
                    .map(|v| match v {
                        None => "NULL".to_string(),
                        Some(s) => value_sql(ty(0), s),
                    })
                    .collect();
                format!("FOR VALUES IN ({})", items.join(", "))
            }
            PartitionBound::Range { lower, upper } => {
                let fmt = |vals: &[RangeValue]| -> String {
                    vals.iter()
                        .enumerate()
                        .map(|(i, v)| match v {
                            RangeValue::MinValue => "MINVALUE".to_string(),
                            RangeValue::MaxValue => "MAXVALUE".to_string(),
                            RangeValue::Value(s) => value_sql(ty(i), s),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!("FOR VALUES FROM ({}) TO ({})", fmt(lower), fmt(upper))
            }
            PartitionBound::Hash { modulus, remainder } => {
                format!("FOR VALUES WITH (modulus {modulus}, remainder {remainder})")
            }
        }
    }

    /// Parse the canonical text written by [`PartitionBound::to_sql`].
    pub fn parse(text: &str) -> Result<PartitionBound> {
        let toks = tokenize(text)?;
        let mut p = Parser { toks, i: 0 };
        if p.word("DEFAULT") {
            return Ok(PartitionBound::Default);
        }
        p.expect_word("FOR")?;
        p.expect_word("VALUES")?;
        if p.word("IN") {
            let vals = p.list()?;
            let mut out = Vec::with_capacity(vals.len());
            for v in vals {
                out.push(match v {
                    Tok::Null => None,
                    Tok::Str(s) | Tok::Num(s) => Some(s),
                    Tok::Word(w) => Some(w.to_ascii_lowercase()),
                    _ => return Err(bad_bound(text)),
                });
            }
            return Ok(PartitionBound::List(out));
        }
        if p.word("FROM") {
            let lower = range_values(p.list()?, text)?;
            p.expect_word("TO")?;
            let upper = range_values(p.list()?, text)?;
            return Ok(PartitionBound::Range { lower, upper });
        }
        if p.word("WITH") {
            let vals = p.list()?;
            let mut modulus = None;
            let mut remainder = None;
            for v in vals {
                if let Tok::Pair(k, n) = v {
                    match k.to_ascii_lowercase().as_str() {
                        "modulus" => modulus = Some(n),
                        "remainder" => remainder = Some(n),
                        _ => return Err(bad_bound(text)),
                    }
                }
            }
            return match (modulus, remainder) {
                (Some(modulus), Some(remainder)) => Ok(PartitionBound::Hash { modulus, remainder }),
                _ => Err(bad_bound(text)),
            };
        }
        Err(bad_bound(text))
    }

    pub fn is_default(&self) -> bool {
        matches!(self, PartitionBound::Default)
    }

    /// Rewrite the values of the key items `rows`, which are rows of a table that had `columns` columns,
    /// after `change` to that table.
    pub(crate) fn reshape_rows(&mut self, rows: &[usize], columns: usize, change: RowChange) -> Result<()> {
        let reshape = |value: &mut String| -> Result<()> {
            *value = reshape_row(value, columns, change)
                .ok_or_else(|| PgError::internal("malformed row in a partition bound"))?;
            Ok(())
        };
        match self {
            PartitionBound::List(values) if rows.contains(&0) => values.iter_mut().flatten().try_for_each(reshape),
            PartitionBound::Range { lower, upper } => {
                for side in [lower, upper] {
                    for (i, value) in side.iter_mut().enumerate() {
                        if let (true, RangeValue::Value(text)) = (rows.contains(&i), value) {
                            reshape(text)?;
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Text of the bound as PostgreSQL prints it for a session: every value is converted to
    /// its key type's datum and printed again with the session's output settings (DateStyle,
    /// ...), because PostgreSQL keeps the datum and not the text it was written with. A value
    /// that its type no longer reads (a `regclass` of a dropped table) keeps the stored text:
    /// a scan of `pg_class` must not fail on it.
    pub fn to_sql_in(&self, env: &dyn TypeEnv, key_types: &[TypeId], out: &IoConfig) -> String {
        let ty = |i: usize| key_types.get(i).copied().unwrap_or(TypeId::TEXT);
        let shown = |i: usize, s: &str| -> String {
            let cfg = io_config();
            let text = io::input(&IoCtx::new(env, &cfg), ty(i), s)
                .and_then(|datum| io::output(&IoCtx::new(env, out), ty(i), &datum));
            value_sql(ty(i), text.as_deref().unwrap_or(s))
        };
        match self {
            PartitionBound::List(vals) => {
                let items: Vec<String> = vals.iter().map(|v| v.as_ref().map_or_else(|| "NULL".to_string(), |s| shown(0, s))).collect();
                format!("FOR VALUES IN ({})", items.join(", "))
            }
            PartitionBound::Range { lower, upper } => {
                let fmt = |vals: &[RangeValue]| -> String {
                    let items: Vec<String> = vals
                        .iter()
                        .enumerate()
                        .map(|(i, v)| match v {
                            RangeValue::MinValue => "MINVALUE".to_string(),
                            RangeValue::MaxValue => "MAXVALUE".to_string(),
                            RangeValue::Value(s) => shown(i, s),
                        })
                        .collect();
                    items.join(", ")
                };
                format!("FOR VALUES FROM ({}) TO ({})", fmt(lower), fmt(upper))
            }
            PartitionBound::Default | PartitionBound::Hash { .. } => self.to_sql(key_types),
        }
    }

    /// Replace each value by what `change` gives for it and its key column, if it gives one.
    /// Returns whether any value changed.
    pub fn change_values(&mut self, mut change: impl FnMut(usize, &str) -> Result<Option<String>>) -> Result<bool> {
        let mut changed = false;
        let mut apply = |i: usize, s: &mut String| -> Result<()> {
            if let Some(new) = change(i, s)? {
                *s = new;
                changed = true;
            }
            Ok(())
        };
        match self {
            PartitionBound::List(vals) => vals.iter_mut().flatten().try_for_each(|s| apply(0, s))?,
            PartitionBound::Range { lower, upper } => {
                for vals in [lower, upper] {
                    for (i, v) in vals.iter_mut().enumerate() {
                        if let RangeValue::Value(s) = v {
                            apply(i, s)?;
                        }
                    }
                }
            }
            PartitionBound::Default | PartitionBound::Hash { .. } => {}
        }
        Ok(changed)
    }

    /// Convert the text values to datums of `key_types`.
    pub fn resolve(&self, env: &dyn TypeEnv, key_types: &[TypeId]) -> Result<ResolvedBound> {
        let cfg = io_config();
        let ctx = IoCtx::new(env, &cfg);
        let input = |i: usize, s: &str| -> Result<Datum> {
            let ty = key_types.get(i).copied().ok_or_else(|| PgError::internal("partition bound wider than its key"))?;
            io::input(&ctx, ty, s)
        };
        Ok(match self {
            PartitionBound::Default => ResolvedBound::Default,
            PartitionBound::List(vals) => {
                let mut out = Vec::with_capacity(vals.len());
                for v in vals {
                    out.push(match v {
                        None => Datum::Null,
                        Some(s) => input(0, s)?,
                    });
                }
                ResolvedBound::List(out)
            }
            PartitionBound::Range { lower, upper } => {
                let conv = |vals: &[RangeValue]| -> Result<Vec<RangeDatum>> {
                    let mut out = Vec::with_capacity(vals.len());
                    for (i, v) in vals.iter().enumerate() {
                        out.push(match v {
                            RangeValue::MinValue => RangeDatum::MinValue,
                            RangeValue::MaxValue => RangeDatum::MaxValue,
                            RangeValue::Value(s) => RangeDatum::Value(input(i, s)?),
                        });
                    }
                    Ok(out)
                };
                ResolvedBound::Range { lower: conv(lower)?, upper: conv(upper)? }
            }
            PartitionBound::Hash { modulus, remainder } => {
                ResolvedBound::Hash { modulus: *modulus, remainder: *remainder }
            }
        })
    }
}

fn bad_bound(text: &str) -> PgError {
    PgError::corruption(format!("invalid stored partition bound: {text}"))
}

fn range_values(vals: Vec<Tok>, text: &str) -> Result<Vec<RangeValue>> {
    let mut out = Vec::with_capacity(vals.len());
    for v in vals {
        out.push(match v {
            Tok::Word(w) if w.eq_ignore_ascii_case("MINVALUE") => RangeValue::MinValue,
            Tok::Word(w) if w.eq_ignore_ascii_case("MAXVALUE") => RangeValue::MaxValue,
            Tok::Word(w) => RangeValue::Value(w.to_ascii_lowercase()),
            Tok::Str(s) | Tok::Num(s) => RangeValue::Value(s),
            _ => return Err(bad_bound(text)),
        });
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    Num(String),
    Null,
    LParen,
    RParen,
    Comma,
    /// `modulus 4` inside WITH (...)
    Pair(String, u32),
}

fn tokenize(text: &str) -> Result<Vec<Tok>> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '(' {
            out.push(Tok::LParen);
            i += 1;
        } else if c == ')' {
            out.push(Tok::RParen);
            i += 1;
        } else if c == ',' {
            out.push(Tok::Comma);
            i += 1;
        } else if c == '\'' {
            let mut s = String::new();
            i += 1;
            loop {
                match chars.get(i) {
                    None => return Err(bad_bound(text)),
                    Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                        s.push('\'');
                        i += 2;
                    }
                    Some('\'') => {
                        i += 1;
                        break;
                    }
                    Some(ch) => {
                        s.push(*ch);
                        i += 1;
                    }
                }
            }
            out.push(Tok::Str(s));
        } else if c.is_ascii_digit() || c == '-' || c == '+' || c == '.' {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '.' | '+' | '-')) {
                i += 1;
            }
            out.push(Tok::Num(chars[start..i].iter().collect()));
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let w: String = chars[start..i].iter().collect();
            if w.eq_ignore_ascii_case("NULL") {
                out.push(Tok::Null);
            } else {
                out.push(Tok::Word(w));
            }
        } else {
            return Err(bad_bound(text));
        }
    }
    // Fold `word number` pairs (hash bounds).
    let mut folded = Vec::with_capacity(out.len());
    let mut k = 0;
    while k < out.len() {
        if let (Tok::Word(w), Some(Tok::Num(n))) = (&out[k], out.get(k + 1)) {
            if let Ok(v) = n.parse::<u32>() {
                folded.push(Tok::Pair(w.clone(), v));
                k += 2;
                continue;
            }
        }
        folded.push(out[k].clone());
        k += 1;
    }
    Ok(folded)
}

struct Parser {
    toks: Vec<Tok>,
    i: usize,
}

impl Parser {
    fn word(&mut self, w: &str) -> bool {
        if let Some(Tok::Word(x)) = self.toks.get(self.i) {
            if x.eq_ignore_ascii_case(w) {
                self.i += 1;
                return true;
            }
        }
        false
    }
    fn expect_word(&mut self, w: &str) -> Result<()> {
        if self.word(w) {
            Ok(())
        } else {
            Err(PgError::corruption(format!("invalid stored partition bound: expected {w}")))
        }
    }
    /// `( item, item, ... )`
    fn list(&mut self) -> Result<Vec<Tok>> {
        if self.toks.get(self.i) != Some(&Tok::LParen) {
            return Err(PgError::corruption("invalid stored partition bound: expected ("));
        }
        self.i += 1;
        let mut out = Vec::new();
        loop {
            match self.toks.get(self.i).cloned() {
                Some(Tok::RParen) => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(Tok::Comma) => self.i += 1,
                Some(t) => {
                    out.push(t);
                    self.i += 1;
                }
                None => return Err(PgError::corruption("invalid stored partition bound: unterminated list")),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

/// Strategy names as PG prints them in errors.
pub fn strategy_name(strategy: u8) -> &'static str {
    match strategy {
        b'h' => "hash",
        b'l' => "list",
        _ => "range",
    }
}

/// Types of the key columns/expressions of `rel`'s partition key.
pub fn key_types(rel: &Relation) -> Vec<TypeId> {
    let Some(key) = &rel.partition_key else { return Vec::new() };
    key_types_of(rel, key)
}

/// Types of the key items of `key` over the columns of `rel`.
pub fn key_types_of(rel: &Relation, key: &PartitionKey) -> Vec<TypeId> {
    let mut exprs = key.expr_types.iter();
    key.columns
        .iter()
        .map(|a| {
            if *a > 0 {
                rel.column(*a).map(|c| c.type_id).unwrap_or(TypeId::TEXT)
            } else {
                exprs.next().copied().unwrap_or(TypeId::TEXT)
            }
        })
        .collect()
}

/// One item of a partition key as `pg_partitioned_table` describes it.
#[derive(Clone, Copy, Debug)]
pub struct KeyItem {
    pub ty: TypeId,
    /// Collation of the column or expression itself.
    pub type_collation: Oid,
    /// `partcollation`: the written `COLLATE`, else `type_collation`.
    pub collation: Oid,
    /// `partclass`.
    pub opclass: Oid,
}

/// The access method whose operator classes order or hash the key.
pub fn key_method(key: &PartitionKey) -> IndexMethod {
    if key.strategy == b'h' {
        IndexMethod::Hash
    } else {
        IndexMethod::Btree
    }
}

/// `bttext_pattern_cmp` and `btbpchar_pattern_cmp`: byte order, which is also the order of
/// `text_ops` and `bpchar_ops` here (`pgarbor_types::compare`).
const PATTERN_COMPARE: [Oid; 2] = [2166, 2180];

/// Whether partitions can be told apart by `opclass`. A hash class needs its extended hash function, which is called for
/// every row. A btree class needs its order comparison function (PG `RelationBuildPartitionKey`).
pub fn supports_opclass(env: &CatalogEnv, _ty: Oid, opclass: Oid, method: IndexMethod) -> bool {
    if method == IndexMethod::Hash {
        return index_am::support_proc(env, opclass, HASH_EXTENDED_PROC).is_some();
    }
    index_am::support_proc(env, opclass, 1).is_some()
}

/// The comparison of the default btree class of `ty`.
fn default_compare(env: &CatalogEnv, ty: Oid, method: IndexMethod) -> Option<Oid> {
    index_am::type_opclass(env, ty, method.am_oid()).and_then(|class| index_am::support_proc(env, class, 1))
}

/// The input type of btree class `opclass`, if the class orders values of `ty` as that other type does.
fn input_order(env: &CatalogEnv, ty: Oid, opclass: Oid) -> Option<Oid> {
    let method = IndexMethod::Btree;
    let proc = index_am::support_proc(env, opclass, 1)?;
    let input = index_am::opclass_input_type(env, opclass).filter(|input| *input != ty)?;
    (default_compare(env, ty, method) != Some(proc) && default_compare(env, input, method) == Some(proc)).then_some(input)
}

/// Return `(by_type, cmp_proc)` for a btree partition key item: `cmp_proc` is `0` when built-in `cmp_datums` on
/// `by_type` matches `opclass`, otherwise the operator class's support function 1 OID (PG `RelationBuildPartitionKey`).
fn custom_cmp_proc(env: &CatalogEnv, ty: Oid, opclass: Oid) -> (TypeId, Oid) {
    let Some(proc) = index_am::support_proc(env, opclass, 1) else {
        return (TypeId::of(ty), 0);
    };
    if let Some(input) = input_order(env, ty, opclass) {
        return (TypeId::of(input), 0);
    }
    if PATTERN_COMPARE.contains(&proc) || default_compare(env, ty, IndexMethod::Btree) == Some(proc) {
        return (TypeId::of(ty), 0);
    }
    let input = index_am::opclass_input_type(env, opclass)
        .filter(|i| !pgarbor_types::registry::is_polymorphic(*i) && *i != oids::RECORD)
        .unwrap_or(ty);
    (TypeId::of(input), proc)
}

/// Callback invoked to evaluate a non-default btree operator class comparison function
/// `(proc_oid, collation_oid, arg_type, left, right) -> Ordering` (PG `FunctionCall2Coll(&partsupfunc[i], ...)`).
pub type CmpFn<'a> = dyn FnMut(Oid, Oid, TypeId, &Datum, &Datum) -> Result<Ordering> + 'a;

/// Default comparator callback used when no executor callback is provided.
/// Refuses non-default operator class comparison functions instead of falling back to built-in order.
pub fn no_custom_cmp(_proc: Oid, _collation: Oid, _ty: TypeId, _a: &Datum, _b: &Datum) -> Result<Ordering> {
    Err(PgError::unimplemented(
        "SQL-30",
        "partition bound validation with a user-defined operator class comparison function",
    ))
}

/// How the values of one key item are ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyOrder {
    /// The type of the item, which bounds and rows have.
    pub ty: TypeId,
    /// The type whose comparison orders them.
    pub by: TypeId,
    pub collation: Oid,
    /// Support function 1 of the operator class when it differs from the built-in default comparison of `by`
    /// (`0` when built-in `cmp_datums` on `by` matches the operator class).
    pub cmp_proc: Oid,
}

/// `value` as a value of `ty`, a type that its own is binary-coercible to.
fn read_as(value: &Datum, ty: TypeId) -> Datum {
    match (ty.oid, value) {
        (pgarbor_types::oids::INT4, Datum::Oid(v)) => Datum::Int4(*v as i32),
        (pgarbor_types::oids::OID, Datum::Int4(v)) => Datum::Oid(*v as u32),
        _ => value.clone(),
    }
}

/// Collations and operator classes of the items of `rel`'s partition key.
pub fn key_items(env: &CatalogEnv, rel: &Relation) -> Vec<KeyItem> {
    let Some(key) = &rel.partition_key else { return Vec::new() };
    let method = key_method(key);
    let written = |list: &[Oid], i: usize| list.get(i).copied().filter(|oid| *oid != 0);
    let mut expr_collations = key.expr_collations.iter();
    key.columns
        .iter()
        .zip(key_types(rel))
        .enumerate()
        .map(|(i, (attnum, ty))| {
            let declared = match rel.column(*attnum).filter(|_| *attnum > 0) {
                Some(column) => Some(column.collation),
                // A catalog written before `expr_collations` has the expression's own collation in
                // `collations`, its text holding any `COLLATE` that was written.
                None => expr_collations.next().copied().or_else(|| written(&key.collations, i)),
            };
            let type_collation = declared.unwrap_or_else(|| env.type_info(ty.oid).map_or(0, |t| t.collation));
            KeyItem {
                ty,
                type_collation,
                collation: written(&key.collations, i).unwrap_or(type_collation),
                opclass: written(&key.opclasses, i)
                    .or_else(|| index_am::default_opclass(env, ty.oid, method))
                    .unwrap_or(0),
            }
        })
        .collect()
}

/// The type and collation of each key item, which the order of bounds and rows depends on.
pub fn key_orders(env: &CatalogEnv, rel: &Relation) -> Vec<KeyOrder> {
    let btree = rel.partition_key.as_ref().is_some_and(|key| key_method(key) == IndexMethod::Btree);
    let order = |item: &KeyItem| {
        let (by, cmp_proc) = if btree {
            custom_cmp_proc(env, item.ty.oid, item.opclass)
        } else {
            (item.ty, 0)
        };
        KeyOrder { ty: item.ty, by, collation: placement_collation(env, rel, item.collation), cmp_proc }
    };
    key_items(env, rel).iter().map(order).collect()
}

/// Whether `rel` is a table of an older build whose rows are not where a collation of its key orders them.
pub fn keeps_byte_order(env: &CatalogEnv, rel: &Relation) -> bool {
    key_items(env, rel).iter().any(|item| placement_collation(env, rel, item.collation) != item.collation)
}

/// The collation that decides where the rows of `rel` go: the key's own `collation`, except in a table of an
/// older build, whose rows were placed in byte order. Those keep it (`C`) where the collation is an ICU one,
/// since rows are not moved.
pub fn placement_collation(env: &CatalogEnv, rel: &Relation, collation: Oid) -> Oid {
    match &rel.partition_key {
        Some(key) if !key.placed_by_collation && env.is_icu_collation(collation) => oids::C_COLLATION,
        _ => collation,
    }
}

/// Display names of the key items (column names; expression text for expressions).
pub fn key_names(env: &CatalogEnv, rel: &Relation) -> Vec<String> {
    let Some(key) = &rel.partition_key else { return Vec::new() };
    let mut exprs = key.exprs.iter();
    key.columns
        .iter()
        .map(|a| {
            if *a > 0 {
                rel.column(*a).map(|c| c.name.clone()).unwrap_or_default()
            } else {
                let sql = exprs.next().map(|e| env.list_stored(TextOwner::Relation(rel.oid), e));
                sql.map(|sql| operand_text(&sql)).unwrap_or_default()
            }
        })
        .collect()
}

/// The text of a key expression as ruleutils puts it in a list of keys.
fn operand_text(sql: &str) -> String {
    if is_function_call(sql) || is_parenthesized(sql) {
        sql.to_string()
    } else {
        format!("({sql})")
    }
}

/// `sql` with `from` replaced by `to` wherever it is not part of a string literal or a longer name.
fn replace_unquoted(sql: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let (mut rest, mut literal, mut previous) = (sql, false, ' ');
    while let Some(c) = rest.chars().next() {
        let in_name = previous.is_alphanumeric() || matches!(previous, '_' | '"' | '.' | '$');
        if let Some(after) = rest.strip_prefix(from).filter(|_| !literal && !in_name) {
            out.push_str(to);
            (rest, previous) = (after, ')');
            continue;
        }
        literal ^= c == '\'';
        out.push(c);
        (rest, previous) = (&rest[c.len_utf8()..], c);
    }
    out
}

/// Whether the whole text is one parenthesized group, such as `(a + 1)`: it is already an operand, so
/// it is not wrapped again (the same test as a call's argument list, which ends at its last token).
fn is_parenthesized(sql: &str) -> bool {
    sql.starts_with('(') && is_function_call(&format!("f{sql}"))
}

/// A plain function call is already a tightly binding SQL operand. Compound expressions can end in
/// a function call as well; check that the opening call parenthesis matches the very last token.
fn is_function_call(sql: &str) -> bool {
    let Some((name, args)) = sql.split_once('(') else { return false };
    if !name.starts_with(|c: char| c.is_alphabetic())
        || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '$'))
    {
        return false;
    }
    let mut depth = 1usize;
    let mut quote = None;
    let mut chars = args.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                if chars.peek().is_some_and(|(_, next)| *next == q) {
                    chars.next();
                } else {
                    quote = None;
                }
            }
        } else {
            match c {
                '\'' | '"' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return i + 1 == args.len();
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// `pg_get_partition_constraintdef(rel)`: the implicit constraint of a partition, ancestors'
/// terms first (PG `get_partition_qual_relid`). `None` for non-partitions and empty constraints.
pub fn constraint_def(env: &CatalogEnv, rel: Oid) -> Result<Option<String>> {
    constraint_text(env, rel, false)
}

/// [`constraint_def`] to be kept as a CHECK constraint of `rel` once it is detached. A whole row is then
/// written as a `ROW` of its columns: a stored cast of the table to its former parent would no longer bind.
pub fn detached_constraint_def(env: &CatalogEnv, rel: Oid) -> Result<Option<String>> {
    constraint_text(env, rel, true)
}

fn constraint_text(env: &CatalogEnv, rel: Oid, detached: bool) -> Result<Option<String>> {
    let snap = env.snapshot();
    let mut chain = snap.partition_ancestors(rel);
    chain.reverse();
    chain.push(rel);
    let mut terms = Vec::new();
    for pair in chain.windows(2) {
        if let [parent, child] = *pair {
            partition_terms(env, parent, child, rel, detached, &mut terms)?;
        }
    }
    Ok((!terms.is_empty()).then(|| joined(terms, " AND ")))
}

fn joined(mut terms: Vec<String>, op: &str) -> String {
    match terms.len() {
        0 => "true".to_string(),
        1 => terms.remove(0),
        _ => format!("({})", terms.join(op)),
    }
}

/// A key item as it appears in a deparsed constraint.
struct KeyText {
    ty: TypeId,
    collation: Oid,
    opclass: Oid,
    /// The column or expression.
    name: String,
    /// The type of `operand`.
    operand_type: Oid,
    /// `name`, relabelled when the operator class takes another type (varchar -> text) or the key has
    /// a collation of its own.
    operand: String,
}

impl KeyText {
    /// PG `get_partition_operator` and `make_partition_op_expr`: the left operand of a comparison.
    fn new(env: &CatalogEnv, item: KeyItem, name: String) -> Result<KeyText> {
        let input = index_am::opclass_input_type(env, item.opclass).unwrap_or(item.ty.oid);
        let generic = input == oids::RECORD || pgarbor_types::registry::is_polymorphic(input);
        let relabel = (item.ty.oid != input && !generic) || item.collation != item.type_collation;
        let operand = if relabel { format!("({name})::{}", format_type(env, input, -1)?) } else { name.clone() };
        let operand_type = if relabel { input } else { item.ty.oid };
        Ok(KeyText { ty: item.ty, collation: item.collation, opclass: item.opclass, name, operand_type, operand })
    }

    /// The test that the key is null, or that it is not. PG's test of a row value here is of the value
    /// itself, not of its fields (`argisrow` false), which SQL writes `IS [NOT] DISTINCT FROM NULL`.
    fn null_test(&self, env: &CatalogEnv, null: bool) -> String {
        let row = self.ty.oid == oids::RECORD || env.type_info(pgarbor_types::registry::base_type(env, self.ty.oid)).is_some_and(|t| t.typtype == b'c');
        let test = match (row, null) {
            (false, true) => "IS NULL",
            (false, false) => "IS NOT NULL",
            (true, true) => "IS NOT DISTINCT FROM NULL",
            (true, false) => "IS DISTINCT FROM NULL",
        };
        format!("({} {test})", self.name)
    }

    /// The operator class's comparison for btree `strategy` (1 `<`, 2 `<=`, 3 `=`, 4 `>=`, 5 `>`).
    /// Written as PG `generate_operator_name` does: bare when the name finds the same operator for
    /// these operands on the search path, else `OPERATOR(schema.name)`.
    fn operator(&self, env: &CatalogEnv, strategy: i16) -> Result<String> {
        let op = index_am::strategy_operator(env, self.opclass, strategy)
            .and_then(|oid| env.operator_info(oid))
            .ok_or_else(|| PgError::internal(format!("missing operator {strategy} in partition operator class {}", self.opclass)))?;
        let visible = env
            .operator_candidates(None, &op.name)
            .and_then(|cands| pgarbor_types::ops::resolve_operator(env, &op.name, Some(self.operand_type), self.ty.oid, &cands))
            .is_ok_and(|found| found.oid == op.oid);
        if visible {
            return Ok(op.name);
        }
        let schema = env
            .snapshot()
            .namespace(op.namespace)
            .map(|n| n.name.clone())
            .or_else(|| crate::builtin::builtin_namespace(op.namespace).map(|n| n.name.to_string()))
            .ok_or_else(|| crate::errors::cache_lookup_failed("schema", op.namespace))?;
        Ok(format!("OPERATOR({}.{})", quote_identifier(&schema).unwrap_or(schema), op.name))
    }

    /// A stored bound value of this key as a deparsed constant.
    fn constant(&self, env: &CatalogEnv, v: &str) -> Result<String> {
        let mut out = const_sql(env, self.ty, v)?;
        if self.collation != 0 && Some(self.collation) != env.type_info(self.ty.oid).map(|t| t.collation) {
            out.push_str(" COLLATE ");
            out.push_str(&crate::deparse::collation_name(env, self.collation)?);
        }
        Ok(out)
    }
}

/// A stored bound value as a deparsed constant (PG `get_const_expr`).
fn const_sql(env: &CatalogEnv, ty: TypeId, v: &str) -> Result<String> {
    let bare = match ty.oid {
        16 => return Ok(if v.starts_with('t') { "true" } else { "false" }.to_string()),
        23 => !v.starts_with('-'),
        1700 => v.starts_with(|c: char| c.is_ascii_digit()) && v.contains(['e', 'E', '.']),
        _ => false,
    };
    let text = if bare { v.to_string() } else { quote_literal(v) };
    let label = match ty.oid {
        23 => !bare,
        1700 => !bare || ty.typmod >= 0,
        _ => true,
    };
    Ok(if label { format!("{text}::{}", format_type(env, ty.oid, ty.typmod)?) } else { text })
}

/// The test that key item `k` equals one of the non-null list values.
fn list_match(env: &CatalogEnv, k: &KeyText, values: &[&str]) -> Result<String> {
    let consts = values.iter().map(|v| k.constant(env, v)).collect::<Result<Vec<_>>>()?;
    let eq = k.operator(env, 3)?;
    Ok(match consts.as_slice() {
        [one] => format!("({} {eq} {one})", k.operand),
        // PG `make_partition_op_expr`: an array-typed key compares each value on its own (an OR of equalities).
        _ if pgarbor_types::registry::is_array_type(env, k.ty.oid) => {
            let terms: Vec<String> = consts.iter().map(|c| format!("({} {eq} {c})", k.operand)).collect();
            format!("({})", terms.join(" OR "))
        }
        _ => format!("({} {eq} ANY (ARRAY[{}]))", k.operand, consts.join(", ")),
    })
}

fn list_terms(env: &CatalogEnv, k: &KeyText, values: &[&str], has_null: bool) -> Result<Vec<String>> {
    Ok(match (has_null, values.is_empty()) {
        (true, true) => vec![k.null_test(env, true)],
        (true, false) => vec![format!("({} OR {})", k.null_test(env, true), list_match(env, k, values)?)],
        (false, true) => Vec::new(),
        (false, false) => vec![k.null_test(env, false), list_match(env, k, values)?],
    })
}

/// The comparisons of one range partition (PG `get_qual_for_range`, without the null tests).
fn range_terms(env: &CatalogEnv, keys: &[KeyText], lower: &[RangeValue], upper: &[RangeValue]) -> Result<Vec<String>> {
    let cmp = |i: usize, strategy: i16, v: &str| -> Result<String> {
        let k = keys.get(i).ok_or_else(|| PgError::internal("range bound longer than partition key"))?;
        Ok(format!("({} {} {})", k.operand, k.operator(env, strategy)?, k.constant(env, v)?))
    };
    let mut terms = Vec::new();
    // Leading columns with equal bounds are plain equalities.
    let mut first = 0;
    while let (Some(RangeValue::Value(l)), Some(RangeValue::Value(u))) = (lower.get(first), upper.get(first)) {
        if l != u || first + 1 >= keys.len() {
            break;
        }
        terms.push(cmp(first, 3, l)?);
        first += 1;
    }
    for (bound, is_lower) in [(lower, true), (upper, false)] {
        let mut arms = Vec::new();
        for last in first..bound.len() {
            let RangeValue::Value(v) = &bound[last] else { break };
            let next = bound.get(last + 1);
            // The arm that includes equality ends the list.
            let inclusive = if is_lower {
                matches!(next, None | Some(RangeValue::MinValue))
            } else {
                matches!(next, Some(RangeValue::MaxValue))
            };
            let op = match (is_lower, inclusive) {
                (true, true) => 4,
                (true, false) => 5,
                (false, true) => 2,
                (false, false) => 1,
            };
            let mut arm = Vec::new();
            for (i, prefix) in bound.iter().enumerate().take(last).skip(first) {
                if let RangeValue::Value(p) = prefix {
                    arm.push(cmp(i, 3, p)?);
                }
            }
            arm.push(cmp(last, op, v)?);
            arms.push(joined(arm, " AND "));
            if inclusive {
                break;
            }
        }
        if !arms.is_empty() {
            terms.push(joined(arms, " OR "));
        }
    }
    Ok(terms)
}

/// Append the terms `child`'s bound under `parent` contributes.
fn partition_terms(env: &CatalogEnv, parent: Oid, child: Oid, asked: Oid, detached: bool, out: &mut Vec<String>) -> Result<()> {
    let snap = env.snapshot();
    let Some(prel) = snap.relation(parent) else { return Ok(()) };
    let (Some(key), Some((_, text))) = (&prel.partition_key, snap.relation(child).and_then(|r| r.partition_of.as_ref()))
    else {
        return Ok(());
    };
    let bound = PartitionBound::parse(text)?;
    let mut exprs = key.exprs.iter();
    let mut keys = Vec::new();
    for (attnum, mut item) in key.columns.iter().zip(key_items(env, prel)) {
        // The constraint says where the rows are: of an older table, in byte order.
        item.collation = placement_collation(env, prel, item.collation);
        let name = match prel.column(*attnum) {
            Some(column) => quote_identifier(&column.name)?,
            None => {
                let expr = exprs.next().ok_or_else(|| PgError::internal("too few partition expressions"))?;
                let sql = env.print_stored(TextOwner::Relation(parent), expr, PrintStyle::default())?;
                // The constraint is of the rows of `asked`: its whole row, converted to the row type
                // of the table whose key this is (PG `map_partition_varattnos`).
                let row_type = format_type(env, prel.rowtype, -1)?;
                let row = match snap.relation(asked) {
                    Some(asked) if !detached => format!("({}.*)::{row_type}", quote_identifier(&asked.name)?),
                    _ => {
                        let live = prel.columns.iter().filter(|c| !c.dropped);
                        let columns = live.map(|c| quote_identifier(&c.name)).collect::<Result<Vec<_>>>()?;
                        format!("ROW({})::{row_type}", columns.join(", "))
                    }
                };
                let whole_row = format!("{}.*", quote_identifier(&prel.name)?);
                match *sql == *whole_row {
                    true => row,
                    false => operand_text(&replace_unquoted(&sql, &whole_row, &row)),
                }
            }
        };
        keys.push(KeyText::new(env, item, name)?);
    }
    let not_null: Vec<String> = keys.iter().map(|k| k.null_test(env, false)).collect();
    match bound {
        PartitionBound::Hash { modulus, remainder } => {
            let names: Vec<&str> = keys.iter().map(|k| k.name.as_str()).collect();
            out.push(format!(
                "satisfies_hash_partition('{parent}'::oid, {modulus}, {remainder}, {})",
                names.join(", ")
            ));
        }
        PartitionBound::List(values) => {
            let Some(k) = keys.first() else { return Ok(()) };
            let present: Vec<&str> = values.iter().flatten().map(String::as_str).collect();
            out.extend(list_terms(env, k, &present, values.iter().any(Option::is_none))?);
        }
        PartitionBound::Range { lower, upper } => {
            out.extend(not_null);
            out.extend(range_terms(env, &keys, &lower, &upper)?);
        }
        // The default partition holds whatever no sibling accepts.
        PartitionBound::Default => {
            let types: Vec<TypeId> = keys.iter().map(|k| k.ty).collect();
            let mut siblings = Vec::new();
            for (oid, sibling) in all_partitions_of(snap, parent)? {
                if sibling != PartitionBound::Default {
                    siblings.push((oid, sibling));
                }
            }
            if siblings.is_empty() {
                return Ok(());
            }
            let inner = match key.strategy {
                b'l' => {
                    let Some(k) = keys.first() else { return Ok(()) };
                    let mut has_null = false;
                    let mut values: Vec<(Datum, &str)> = Vec::new();
                    for (_, sibling) in &siblings {
                        let (PartitionBound::List(texts), ResolvedBound::List(datums)) =
                            (sibling, sibling.resolve(env, &types)?)
                        else {
                            continue;
                        };
                        for (text, datum) in texts.iter().zip(datums) {
                            match text {
                                Some(text) => values.push((datum, text)),
                                None => has_null = true,
                            }
                        }
                    }
                    let mut failed = None;
                    values.sort_by(|a, b| {
                        let (by, cmp_proc) = custom_cmp_proc(env, k.ty.oid, k.opclass);
                        cmp_key(env, &[KeyOrder { ty: k.ty, by, collation: k.collation, cmp_proc }], 0, &a.0, &b.0).unwrap_or_else(|e| {
                            failed = Some(e);
                            Ordering::Equal
                        })
                    });
                    if let Some(e) = failed {
                        return Err(e);
                    }
                    let values: Vec<&str> = values.iter().map(|(_, text)| *text).collect();
                    joined(list_terms(env, k, &values, has_null)?, " AND ")
                }
                _ => {
                    let ordered = order_partitions(snap, prel, siblings.iter().map(|(oid, _)| *oid).collect());
                    let mut items = Vec::new();
                    for oid in ordered {
                        if let Some((_, PartitionBound::Range { lower, upper })) = siblings.iter().find(|(o, _)| *o == oid) {
                            items.push(joined(range_terms(env, &keys, lower, upper)?, " AND "));
                        }
                    }
                    let mut all = not_null;
                    all.push(joined(items, " OR "));
                    joined(all, " AND ")
                }
            };
            out.push(format!("(NOT {inner})"));
        }
    }
    Ok(())
}

/// Direct partitions of `parent` with their stored bounds, ordered by OID. Without one that is being
/// detached concurrently.
pub fn partitions_of(snap: &CatalogSnapshot, parent: Oid) -> Result<Vec<(Oid, PartitionBound)>> {
    let mut out = all_partitions_of(snap, parent)?;
    out.retain(|(oid, _)| !snap.relation(*oid).is_some_and(|r| snap.is_leaving(r)));
    Ok(out)
}

/// [`partitions_of`] with the partition that is being detached: its bound counts until that is done.
pub fn all_partitions_of(snap: &CatalogSnapshot, parent: Oid) -> Result<Vec<(Oid, PartitionBound)>> {
    let mut out = Vec::new();
    for r in snap.user_relations() {
        if let Some((p, text)) = &r.partition_of {
            if *p == parent {
                out.push((r.oid, PartitionBound::parse(text)?));
            }
        }
    }
    out.sort_by_key(|(o, _)| *o);
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Comparisons
// ---------------------------------------------------------------------------------------------

/// `a` against `b` as values of key item `i`, in the order of its collation (PG `FunctionCall2Coll`).
pub fn cmp_key(env: &dyn TypeEnv, keys: &[KeyOrder], i: usize, a: &Datum, b: &Datum) -> Result<Ordering> {
    cmp_key_with(env, keys, i, a, b, &mut no_custom_cmp)
}

/// [`cmp_key`] using `cmp` when the key item has a non-default operator class comparison function.
/// PG `FunctionCall2Coll(&partsupfunc[i], partcollation[i], a, b)`.
pub fn cmp_key_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    i: usize,
    a: &Datum,
    b: &Datum,
    cmp: &mut CmpFn<'_>,
) -> Result<Ordering> {
    let text = KeyOrder { ty: TypeId::TEXT, by: TypeId::TEXT, collation: 0, cmp_proc: 0 };
    let key = keys.get(i).copied().unwrap_or(text);
    if key.cmp_proc != 0 {
        if key.by == key.ty {
            return cmp(key.cmp_proc, key.collation, key.by, a, b);
        }
        return cmp(key.cmp_proc, key.collation, key.by, &read_as(a, key.by), &read_as(b, key.by));
    }
    if key.by == key.ty {
        return with_collation(env, key.collation, |env| cmp_datums(env, key.by, a, b));
    }
    with_collation(env, key.collation, |env| cmp_datums(env, key.by, &read_as(a, key.by), &read_as(b, key.by)))
}

fn key_types_only(keys: &[KeyOrder]) -> Vec<TypeId> {
    keys.iter().map(|k| k.ty).collect()
}

/// Compare a range bound value list with a key tuple's prefix: `bound` vs `key` (PG
/// `partition_rbound_datum_cmp`).
fn cmp_bound_key_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    bound: &[RangeDatum],
    key: &[Datum],
    cmp: &mut CmpFn<'_>,
) -> Result<Ordering> {
    for (i, b) in bound.iter().enumerate() {
        let o = match b {
            RangeDatum::MinValue => Ordering::Less,
            RangeDatum::MaxValue => Ordering::Greater,
            RangeDatum::Value(v) => {
                let k = key.get(i).cloned().unwrap_or(Datum::Null);
                cmp_key_with(env, keys, i, v, &k, cmp)?
            }
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    Ok(Ordering::Equal)
}

/// Compare two range bound value lists (MINVALUE < any value < MAXVALUE).
pub fn cmp_bounds(env: &dyn TypeEnv, keys: &[KeyOrder], a: &[RangeDatum], b: &[RangeDatum]) -> Result<Ordering> {
    cmp_bounds_with(env, keys, a, b, &mut no_custom_cmp)
}

/// [`cmp_bounds`] using `cmp` for non-default operator class comparison functions (PG `partition_rbound_cmp`).
pub fn cmp_bounds_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    a: &[RangeDatum],
    b: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Ordering> {
    for i in 0..a.len().max(b.len()) {
        let rank = |d: Option<&RangeDatum>| match d {
            Some(RangeDatum::MinValue) => 0,
            Some(RangeDatum::Value(_)) => 1,
            Some(RangeDatum::MaxValue) | None => 2,
        };
        let (x, y) = (a.get(i), b.get(i));
        let o = match (x, y) {
            (Some(RangeDatum::Value(p)), Some(RangeDatum::Value(q))) => {
                cmp_key_with(env, keys, i, p, q, cmp)?
            }
            _ => rank(x).cmp(&rank(y)),
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
        // After an infinite value the remaining values do not matter.
        if !matches!(x, Some(RangeDatum::Value(_))) {
            break;
        }
    }
    Ok(Ordering::Equal)
}

/// Does `key` (one datum per key item) satisfy `bound`? DEFAULT is never matched here (the caller
/// treats it as "no other partition matched"). `hash` computes the combined row hash.
pub fn bound_accepts(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    bound: &ResolvedBound,
    key: &[Datum],
    row_hash: &mut dyn FnMut() -> Result<u64>,
) -> Result<bool> {
    bound_accepts_with(env, keys, bound, key, row_hash, &mut no_custom_cmp)
}

/// [`bound_accepts`] using `cmp` for non-default operator class comparison functions.
pub fn bound_accepts_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    bound: &ResolvedBound,
    key: &[Datum],
    row_hash: &mut dyn FnMut() -> Result<u64>,
    cmp: &mut CmpFn<'_>,
) -> Result<bool> {
    match bound {
        ResolvedBound::Default => Ok(false),
        ResolvedBound::List(vals) => {
            let k = key.first().cloned().unwrap_or(Datum::Null);
            for v in vals {
                if v.is_null() != k.is_null() {
                    continue;
                }
                if k.is_null() || cmp_key_with(env, keys, 0, v, &k, cmp)? == Ordering::Equal {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ResolvedBound::Range { lower, upper } => {
            if key.iter().any(|d| d.is_null()) {
                return Ok(false);
            }
            Ok(cmp_bound_key_with(env, keys, lower, key, cmp)? != Ordering::Greater
                && cmp_bound_key_with(env, keys, upper, key, cmp)? == Ordering::Greater)
        }
        ResolvedBound::Hash { modulus, remainder } => {
            let h = row_hash()?;
            Ok(*modulus > 0 && h % (*modulus as u64) == *remainder as u64)
        }
    }
}

/// PG `hash_combine64`.
pub fn hash_combine64(a: u64, b: u64) -> u64 {
    a ^ (b
        .wrapping_add(0x49a0_f4dd_15e5_a8e3)
        .wrapping_add(a << 54)
        .wrapping_add(a >> 7))
}

/// Support function of a hash operator class that takes a seed (`HASHEXTENDED_PROC`).
pub const HASH_EXTENDED_PROC: i16 = 2;

/// The function that hashes the values of key item `item`: the extended hash function of its operator class.
pub fn hash_proc(env: &CatalogEnv, item: &KeyItem) -> Option<Oid> {
    index_am::support_proc(env, item.opclass, HASH_EXTENDED_PROC)
}

/// [`hash_proc`] of every key item of the hash partitioned table `rel`, or the error of `RelationBuildPartitionKey` for an
/// operator class without one.
pub fn hash_procs(env: &CatalogEnv, rel: &Relation) -> Result<Vec<Oid>> {
    let proc = |item: &KeyItem| {
        hash_proc(env, item).ok_or_else(|| {
            let class = env.snapshot().user_opclass(item.opclass);
            let name = class.map(|c| c.name.as_str()).unwrap_or_default();
            let input = class.map_or(item.ty.oid, |c| c.input_type);
            let ty = pgarbor_types::names::format_type(env, input, -1).unwrap_or_default();
            PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("operator class \"{name}\" of access method hash is missing support function {HASH_EXTENDED_PROC} for type {ty}"),
            )
        })
    };
    key_items(env, rel).iter().map(proc).collect()
}

/// The extended hash support function (`amprocnum` 2 of the default hash operator class) for
/// values of type `ty`, e.g. `hashint4extended` for int4.
pub fn hash_extended_proc(env: &dyn TypeEnv, ty: Oid) -> Option<Oid> {
    let lookup = |t: Oid| -> Option<Oid> {
        let key = t.to_string();
        let family: Oid = crate::builtin::OPCLASSES.rows.iter().find_map(|r| {
            let method = r.get(1).copied().flatten()?;
            let intype = r.get(6).copied().flatten()?;
            let default = r.get(7).copied().flatten()?;
            if method == "405" && intype == key && default == "t" {
                r.get(5).copied().flatten()?.parse().ok()
            } else {
                None
            }
        })?;
        crate::builtin::ext_rows::AMPROCS
            .iter()
            .find(|(_, f, l, rt, n, _)| *f == family && *l == t && *rt == t && *n == 2)
            .map(|(_, _, _, _, _, p)| *p)
    };
    if let Some(p) = lookup(ty) {
        return Some(p);
    }
    // Binary-coercible fallbacks (varchar/bpchar use the text family; enums use anyenum).
    let info = env.type_info(ty)?;
    if info.basetype != 0 && info.basetype != ty {
        return hash_extended_proc(env, info.basetype);
    }
    match info.category {
        b'S' => lookup(25),
        b'E' => lookup(3500),
        b'A' => lookup(2277),
        _ => None,
    }
}

/// Bound vs bound overlap checks for a new partition (PG `check_new_partition_bound`).
/// `existing` lists `(name, bound)` of the parent's current partitions; `pos` gives error cursors.
pub fn check_new_partition_bound(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    new_name: &str,
    new_bound: &ResolvedBound,
    existing: &[(String, ResolvedBound)],
    pos: &BoundPositions,
) -> Result<()> {
    check_new_partition_bound_with(env, keys, new_name, new_bound, existing, pos, &mut no_custom_cmp)
}

/// [`check_new_partition_bound`] using `cmp` for non-default operator class comparison functions
/// (PG `check_new_partition_bound`).
pub fn check_new_partition_bound_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    new_name: &str,
    new_bound: &ResolvedBound,
    existing: &[(String, ResolvedBound)],
    pos: &BoundPositions,
    cmp: &mut CmpFn<'_>,
) -> Result<()> {
    let overlap = |other: &str, at: Option<u32>| {
        let e = PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("partition \"{new_name}\" would overlap partition \"{other}\""),
        );
        match at {
            Some(p) => e.with_position(p),
            None => e,
        }
    };
    match new_bound {
        ResolvedBound::Default => {
            if let Some((n, _)) = existing.iter().find(|(_, b)| matches!(b, ResolvedBound::Default)) {
                let e = PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("partition \"{new_name}\" conflicts with existing default partition \"{n}\""),
                );
                return Err(match pos.spec {
                    Some(p) => e.with_position(p),
                    None => e,
                });
            }
        }
        ResolvedBound::List(vals) => {
            for (i, v) in vals.iter().enumerate() {
                for (name, b) in existing {
                    if let ResolvedBound::List(other) = b {
                        for o in other {
                            let same = match (v.is_null(), o.is_null()) {
                                (true, true) => true,
                                (false, false) => cmp_key_with(env, keys, 0, v, o, cmp)? == Ordering::Equal,
                                _ => false,
                            };
                            if same {
                                return Err(overlap(name, pos.list.get(i).copied().flatten()));
                            }
                        }
                    }
                }
            }
        }
        ResolvedBound::Range { lower, upper } => {
            if let Some(i) = first_difference_gt_with(env, keys, lower, upper, cmp)? {
                let e = PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("empty range bound specified for partition \"{new_name}\""),
                )
                .with_detail(format!(
                    "Specified lower bound {} is greater than or equal to upper bound {}.",
                    range_text(env, &key_types_only(keys), lower)?,
                    range_text(env, &key_types_only(keys), upper)?
                ));
                return Err(match pos.lower.get(i).copied().flatten() {
                    Some(p) => e.with_position(p),
                    None => e,
                });
            }
            // The existing partition containing the new lower bound, else the next one above it.
            let mut containing: Option<&String> = None;
            let mut next: Option<(&String, &Vec<RangeDatum>)> = None;
            for (name, b) in existing {
                if let ResolvedBound::Range { lower: l2, upper: u2 } = b {
                    if cmp_bounds_with(env, keys, l2, lower, cmp)? != Ordering::Greater
                        && cmp_bounds_with(env, keys, lower, u2, cmp)? == Ordering::Less
                    {
                        containing = Some(name);
                        break;
                    }
                    if cmp_bounds_with(env, keys, l2, lower, cmp)? == Ordering::Greater {
                        let better = match next {
                            None => true,
                            Some((_, nl)) => cmp_bounds_with(env, keys, l2, nl, cmp)? == Ordering::Less,
                        };
                        if better {
                            next = Some((name, l2));
                        }
                    }
                }
            }
            if let Some(name) = containing {
                // PG reports the key where the last comparison of its search of all bounds differed.
                let at = match last_probe_with(env, keys, existing, lower, cmp)? {
                    Some(i) => pos.lower.get(i).copied().flatten(),
                    None => pos.lower.first().copied().flatten(),
                };
                return Err(overlap(name, at));
            }
            if let Some((name, nl)) = next {
                if cmp_bounds_with(env, keys, nl, upper, cmp)? == Ordering::Less {
                    let at = match diff_index_with(env, keys, upper, nl, cmp)? {
                        Some(i) => pos.upper.get(i).copied().flatten(),
                        None => pos.upper.first().copied().flatten(),
                    };
                    return Err(overlap(name, at));
                }
            }
        }
        ResolvedBound::Hash { modulus, remainder } => {
            // Every modulus must be a factor of the next larger one.
            let mut others: Vec<(&String, u32, u32)> = existing
                .iter()
                .filter_map(|(n, b)| match b {
                    ResolvedBound::Hash { modulus, remainder } => Some((n, *modulus, *remainder)),
                    _ => None,
                })
                .collect();
            others.sort_by_key(|(_, m, r)| (*m, *r));
            if !others.is_empty() {
                let prev = others.iter().filter(|(_, m, r)| (*m, *r) <= (*modulus, *remainder)).last();
                match prev {
                    None => {
                        let (n, m, _) = others[0];
                        if m % modulus != 0 {
                            return Err(PgError::new(
                                SqlState::INVALID_OBJECT_DEFINITION,
                                "every hash partition modulus must be a factor of the next larger modulus",
                            )
                            .with_detail(format!(
                                "The new modulus {modulus} is not a factor of {m}, the modulus of existing partition \"{n}\"."
                            )));
                        }
                    }
                    Some((n, m, r)) => {
                        if modulus % m != 0 {
                            return Err(PgError::new(
                                SqlState::INVALID_OBJECT_DEFINITION,
                                "every hash partition modulus must be a factor of the next larger modulus",
                            )
                            .with_detail(format!(
                                "The new modulus {modulus} is not divisible by {m}, the modulus of existing partition \"{n}\"."
                            )));
                        }
                        if let Some((n2, m2, _)) = others.iter().find(|(_, m2, r2)| (*m2, *r2) > (*m, *r)) {
                            if m2 % modulus != 0 {
                                return Err(PgError::new(
                                    SqlState::INVALID_OBJECT_DEFINITION,
                                    "every hash partition modulus must be a factor of the next larger modulus",
                                )
                                .with_detail(format!(
                                    "The new modulus {modulus} is not a factor of {m2}, the modulus of existing partition \"{n2}\"."
                                )));
                            }
                        }
                        let _ = n;
                    }
                }
            }
            for (n, m, r) in &others {
                let small = (*m).min(*modulus);
                if remainder % small == r % small {
                    return Err(overlap(n, pos.bound_keyword));
                }
            }
        }
    }
    Ok(())
}

/// Index of the first column where `a` and `b` differ (None when equal).
/// The first key item at which `probe` differs from the last bound that PG's `partition_range_bsearch` compares it with.
fn last_probe_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    existing: &[(String, ResolvedBound)],
    probe: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Option<usize>> {
    // Each distinct bound, and whether it ends a partition: PG `boundinfo->datums` and `indexes`.
    let mut bounds: Vec<(&[RangeDatum], bool)> = Vec::new();
    for (_, bound) in existing {
        let ResolvedBound::Range { lower, upper } = bound else { continue };
        for (end, is_upper) in [(lower, false), (upper, true)] {
            let mut at = 0;
            let mut seen = false;
            while let Some((other, ends)) = bounds.get_mut(at) {
                match cmp_bounds_with(env, keys, other, end, cmp)? {
                    Ordering::Less => at += 1,
                    order => {
                        seen = order == Ordering::Equal;
                        *ends |= seen && is_upper;
                        break;
                    }
                }
            }
            if !seen {
                bounds.insert(at, (end, is_upper));
            }
        }
    }
    let (mut low, mut high, mut last) = (0, bounds.len(), None);
    while low < high {
        let middle = (low + high - 1) / 2;
        let Some((bound, ends)) = bounds.get(middle) else { break };
        last = diff_index_with(env, keys, bound, probe, cmp)?;
        match cmp_bounds_with(env, keys, bound, probe, cmp)? {
            Ordering::Less => low = middle + 1,
            // The probe is a lower bound: it sorts after an upper bound of the same values.
            Ordering::Equal if *ends => low = middle + 1,
            Ordering::Equal => break,
            Ordering::Greater => high = middle,
        }
    }
    Ok(last)
}

fn diff_index_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    a: &[RangeDatum],
    b: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Option<usize>> {
    for i in 0..a.len().min(b.len()) {
        if cmp_bounds_with(env, keys.get(i..).unwrap_or_default(), &a[i..=i], &b[i..=i], cmp)? != Ordering::Equal {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// For an empty range check: the column index where `lower >= upper` is decided, `None` when
/// lower < upper.
fn first_difference_gt_with(
    env: &dyn TypeEnv,
    keys: &[KeyOrder],
    lower: &[RangeDatum],
    upper: &[RangeDatum],
    cmp: &mut CmpFn<'_>,
) -> Result<Option<usize>> {
    if cmp_bounds_with(env, keys, lower, upper, cmp)? == Ordering::Less {
        return Ok(None);
    }
    Ok(Some(diff_index_with(env, keys, lower, upper, cmp)?.unwrap_or(0)))
}

/// `(1, MAXVALUE)` style text of a resolved range bound (error details).
pub fn range_text(env: &dyn TypeEnv, types: &[TypeId], vals: &[RangeDatum]) -> Result<String> {
    let cfg = io_config();
    let ctx = IoCtx::new(env, &cfg);
    let mut parts = Vec::with_capacity(vals.len());
    for (i, v) in vals.iter().enumerate() {
        parts.push(match v {
            RangeDatum::MinValue => "MINVALUE".to_string(),
            RangeDatum::MaxValue => "MAXVALUE".to_string(),
            RangeDatum::Value(d) => {
                let ty = types.get(i).copied().unwrap_or(TypeId::TEXT);
                value_sql(ty, &io::output(&ctx, ty, d)?)
            }
        });
    }
    Ok(format!("({})", parts.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_constraint_terms_match_oracle() {
        let (_kv, env) = crate::testing::bootstrapped().expect("env");
        let key = |name: &str| KeyText { ty: TypeId::INT4, collation: 0, opclass: 1978, name: name.into(), operand_type: 23, operand: name.into() };
        let v = |s: &str| RangeValue::Value(s.into());
        let terms = range_terms(&env, &[key("a"), key("b")], &[v("1"), v("2")], &[v("1"), v("5")]).expect("terms");
        assert_eq!(terms, ["(a = 1)", "(b >= 2)", "(b < 5)"]);
        let terms = range_terms(&env, &[key("a"), key("b")], &[v("-3"), RangeValue::MinValue], &[v("3"), v("4")]).expect("terms");
        assert_eq!(terms, ["(a >= '-3'::integer)", "((a < 3) OR ((a = 3) AND (b < 4)))"]);
    }

    #[test]
    fn bound_text_round_trip() {
        let b = PartitionBound::List(vec![Some("west".into()), None, Some("o'x".into())]);
        let t = b.to_sql(&[TypeId::TEXT]);
        assert_eq!(t, "FOR VALUES IN ('west', NULL, 'o''x')");
        assert_eq!(PartitionBound::parse(&t).expect("parse"), b);
        let r = PartitionBound::Range {
            lower: vec![RangeValue::MinValue, RangeValue::Value("5".into())],
            upper: vec![RangeValue::Value("10".into()), RangeValue::MaxValue],
        };
        let t = r.to_sql(&[TypeId::INT4, TypeId::INT4]);
        assert_eq!(t, "FOR VALUES FROM (MINVALUE, 5) TO (10, MAXVALUE)");
        assert_eq!(PartitionBound::parse(&t).expect("parse"), r);
        let h = PartitionBound::Hash { modulus: 4, remainder: 3 };
        assert_eq!(h.to_sql(&[]), "FOR VALUES WITH (modulus 4, remainder 3)");
        assert_eq!(PartitionBound::parse(&h.to_sql(&[])).expect("parse"), h);
        assert_eq!(PartitionBound::parse("DEFAULT").expect("parse"), PartitionBound::Default);
    }

    #[test]
    fn hash_combine_matches_pg() {
        assert_eq!(hash_combine64(0, 0), 0x49a0_f4dd_15e5_a8e3);
    }
}

/// Partitions in PG partition-descriptor order: range by lower bound, list by smallest value
/// (NULL-only partitions after), hash by (modulus, remainder), DEFAULT last. Unparsable bounds
/// keep OID order.
pub fn order_partitions(snap: &CatalogSnapshot, parent: &Relation, children: Vec<Oid>) -> Vec<Oid> {
    order_partitions_with(snap, parent, children, &mut no_custom_cmp)
}

/// [`order_partitions`] using `cmp` for non-default operator class comparison functions.
/// If a comparison fails (e.g., no executor callback for a user-defined opclass), falls back to OID order.
pub fn order_partitions_with(
    snap: &CatalogSnapshot,
    parent: &Relation,
    children: Vec<Oid>,
    cmp: &mut CmpFn<'_>,
) -> Vec<Oid> {
    let env = crate::env::CatalogEnv::with_default_path(snap.clone());
    let keys = key_orders(&env, parent);
    let types = key_types_only(&keys);
    let mut items: Vec<(Oid, ResolvedBound)> = Vec::with_capacity(children.len());
    for c in &children {
        let Some((_, text)) = snap.relation(*c).and_then(|r| r.partition_of.clone()) else { return children };
        let Ok(b) = PartitionBound::parse(&text) else { return children };
        let Ok(rb) = b.resolve(&env, &types) else { return children };
        items.push((*c, rb));
    }
    let rank = |b: &ResolvedBound| match b {
        ResolvedBound::Default => 3,
        ResolvedBound::List(v) if v.iter().all(|d| d.is_null()) => 2,
        _ => 1,
    };
    let mut first = |b: &ResolvedBound| -> Option<Datum> {
        match b {
            ResolvedBound::List(v) => {
                let mut best: Option<Datum> = None;
                for d in v.iter().filter(|d| !d.is_null()) {
                    let better = match &best {
                        None => true,
                        Some(cur) => {
                            cmp_key_with(&env, &keys, 0, d, cur, cmp).ok() == Some(Ordering::Less)
                        }
                    };
                    if better {
                        best = Some(d.clone());
                    }
                }
                best
            }
            _ => None,
        }
    };
    let firsts: Vec<Option<Datum>> = items.iter().map(|(_, b)| first(b)).collect();
    let mut indexed: Vec<(usize, Oid, ResolvedBound)> = items
        .into_iter()
        .enumerate()
        .map(|(idx, (o, b))| (idx, o, b))
        .collect();
    indexed.sort_by(|(ai, ao, a), (bi, bo, b)| {
        let r = rank(a).cmp(&rank(b));
        if r != Ordering::Equal {
            return r;
        }
        let o = match (a, b) {
            (ResolvedBound::Range { lower: la, .. }, ResolvedBound::Range { lower: lb, .. }) => {
                cmp_bounds_with(&env, &keys, la, lb, cmp).unwrap_or(Ordering::Equal)
            }
            (ResolvedBound::List(_), ResolvedBound::List(_)) => match (firsts.get(*ai).and_then(Option::as_ref), firsts.get(*bi).and_then(Option::as_ref)) {
                (Some(x), Some(y)) => {
                    cmp_key_with(&env, &keys, 0, x, y, cmp).unwrap_or(Ordering::Equal)
                }
                _ => Ordering::Equal,
            },
            (ResolvedBound::Hash { modulus: ma, remainder: ra }, ResolvedBound::Hash { modulus: mb, remainder: rb }) => {
                (ma, ra).cmp(&(mb, rb))
            }
            _ => Ordering::Equal,
        };
        o.then(ao.cmp(bo))
    });
    indexed.into_iter().map(|(_, o, _)| o).collect()
}
