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
use pgarbor_common::{PgError, Result};
use pgarbor_types::context::{IoConfig, IoCtx};
use pgarbor_types::{io, Datum, TypeEnv, TypeId};

#[path = "partition_bounds.rs"]
mod partition_bounds;
#[path = "partition_constraint.rs"]
mod partition_constraint;
pub use self::partition_bounds::{
    bound_accepts, bound_accepts_with, cmp_bounds, cmp_bounds_with, cmp_key, cmp_key_with,
    hash_combine64, hash_extended_proc, hash_proc, hash_procs, order_partitions,
    order_partitions_with, range_text, check_new_partition_bound, check_new_partition_bound_with,
    HASH_EXTENDED_PROC,
};
pub use self::partition_constraint::{
    all_partitions_of, constraint_def, detached_constraint_def, keeps_byte_order, key_items,
    key_method, key_names, key_orders, key_types, key_types_of, no_custom_cmp, partitions_of,
    placement_collation, strategy_name, supports_opclass, CmpFn, KeyItem, KeyOrder,
};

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
        if let (Tok::Word(w), Some(Tok::Num(n))) = (&out[k], out.get(k + 1))
            && let Ok(v) = n.parse::<u32>() {
                folded.push(Tok::Pair(w.clone(), v));
                k += 2;
                continue;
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
        if let Some(Tok::Word(x)) = self.toks.get(self.i)
            && x.eq_ignore_ascii_case(w) {
                self.i += 1;
                return true;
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


#[cfg(test)]
mod tests {
    use super::*;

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
