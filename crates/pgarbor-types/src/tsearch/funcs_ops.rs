//! tsvector editing, parser/dictionary inspection, statistics, and query rewriting helpers for `tsearch::funcs`.
use super::*;

// --- tsvector editing ------------------------------------------------------------------------

fn weight_code(c: u8) -> TsResult<u16> {
    match c {
        b'A' | b'a' => Ok(3),
        b'B' | b'b' => Ok(2),
        b'C' | b'c' => Ok(1),
        b'D' | b'd' => Ok(0),
        _ => Err(invalid(format!("unrecognized weight: \"{}\"", char::from(c)))),
    }
}

fn char_code(d: &Datum) -> TsResult<u8> {
    match d {
        Datum::Char(c) => Ok(*c),
        other => Err(type_mismatch("\"char\"", other)),
    }
}

/// The non-null elements of a text array.
pub(super) fn strings(d: &Datum) -> TsResult<Vec<String>> {
    array(d)?.items.iter().filter(|i| !i.is_null()).map(|i| text(i).map(str::to_string)).collect()
}

pub(super) fn setweight(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let weight = weight_code(char_code(arg(args, 1)?)?)?;
    let only = args.get(2).map(strings).transpose()?;
    Ok(new_vector(vector(arg(args, 0)?)?.set_weight(weight, only.as_deref())))
}

pub(super) fn ts_filter(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let mut mask = 0u8;
    for item in &array(&args[1])?.items {
        if item.is_null() {
            return Err(null_element("weight array may not contain nulls"));
        }
        mask |= 1 << weight_code(char_code(item)?)?;
    }
    Ok(new_vector(vector(&args[0])?.filter(mask)))
}

pub(super) fn array_to_tsvector(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let mut lexemes = Vec::new();
    for item in &array(&args[0])?.items {
        if item.is_null() {
            return Err(null_element("lexeme array may not contain nulls"));
        }
        let word = text(item)?;
        if word.is_empty() {
            return Err(PgError::new(SqlState(*b"2200F"), "lexeme array may not contain empty strings"));
        }
        lexemes.push(Lexeme { word: word.to_string(), positions: Vec::new() });
    }
    Ok(new_vector(TsVector::from_lexemes(lexemes)?))
}

fn iterate(rows: Vec<Datum>) -> SetIter {
    Box::new(rows.into_iter().map(Ok))
}

pub(super) fn unnest(args: &[Datum], _: &FuncCtx) -> TsResult<SetIter> {
    let rows = vector(&args[0])?
        .lexemes()
        .iter()
        .map(|l| {
            let (positions, weights) = if l.positions.is_empty() {
                (Datum::Null, Datum::Null)
            } else {
                (
                    Datum::array(Array::from_vec(
                        oids::INT2,
                        l.positions.iter().map(|p| Datum::Int2(pos_of(*p) as i16)).collect(),
                    )),
                    text_array(l.positions.iter().map(|p| weight_letter(weight_of(*p)).to_string())),
                )
            };
            Datum::record(vec![Datum::Text(l.word.clone()), positions, weights])
        })
        .collect();
    Ok(iterate(rows))
}

// --- parser and dictionaries -----------------------------------------------------------------

/// The only parser is `default`.
fn check_parser(d: &Datum) -> TsResult<()> {
    match d {
        Datum::Oid(id) if *id == super::super::config::DEFAULT_PARSER => Ok(()),
        Datum::Oid(id) => Err(PgError::internal(format!("cache lookup failed for text search parser {id}"))),
        Datum::Text(name) if name == "default" || name == "pg_catalog.default" => Ok(()),
        Datum::Text(name) => Err(PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("text search parser \"{name}\" does not exist"),
        )),
        other => Err(type_mismatch("parser", other)),
    }
}

pub(super) fn token_types(args: &[Datum], _: &FuncCtx) -> TsResult<SetIter> {
    check_parser(&args[0])?;
    let rows = parser::TOKEN_TYPES
        .iter()
        .enumerate()
        .map(|(i, (alias, description))| {
            Datum::record(vec![Datum::Int4(i as i32 + 1), Datum::text(*alias), Datum::text(*description)])
        })
        .collect();
    Ok(iterate(rows))
}

pub(super) fn ts_parse(args: &[Datum], ctx: &FuncCtx) -> TsResult<SetIter> {
    check_parser(&args[0])?;
    let rows = parser::parse_in(ctx.env.database_text().encoding, text(&args[1])?)?
        .into_iter()
        .map(|t| Datum::record(vec![Datum::Int4(i32::from(t.kind)), Datum::text(t.text)]))
        .collect();
    Ok(iterate(rows))
}

pub(super) fn ts_debug(args: &[Datum], ctx: &FuncCtx) -> TsResult<SetIter> {
    let (config, rest) = configured(args, explicit_config(ctx), ctx)?;
    let dictionaries = |ids: &[u32]| {
        Datum::array(Array::from_vec(oids::REGDICTIONARY, ids.iter().map(|d| Datum::Oid(*d)).collect()))
    };
    let mut rows = Vec::new();
    for token in parser::parse_in(ctx.env.database_text().encoding, text(arg(rest, 0)?)?)? {
        let (alias, description) = parser::TOKEN_TYPES[usize::from(token.kind) - 1];
        let chain = config.mappings.get(&i32::from(token.kind)).map_or(&[][..], Vec::as_slice);
        let (dictionary, lexemes) = match build::lexize_token(ctx, &config, token.kind, token.text)? {
            Some((id, lexemes)) => (Datum::Oid(id), text_array(lexemes)),
            None => (Datum::Null, Datum::Null),
        };
        rows.push(Datum::record(vec![
            Datum::text(alias),
            Datum::text(description),
            Datum::text(token.text),
            dictionaries(chain),
            dictionary,
            lexemes,
        ]));
    }
    Ok(iterate(rows))
}

pub(super) fn ts_lexize(args: &[Datum], ctx: &FuncCtx) -> TsResult<Datum> {
    let dictionary = build::dictionary_of(ctx, oid(&args[0])?)?;
    Ok(build::lexize(ctx, &dictionary, text(&args[1])?).map_or(Datum::Null, text_array))
}

// --- statistics and rewriting from a query ---------------------------------------------------
//
// The executor runs the query text and passes the result here.

/// Whether a builtin takes SQL text that the executor has to run.
pub fn takes_query(proc: &BuiltinProc) -> bool {
    matches!(proc.prosrc, "ts_stat1" | "ts_stat2" | "tsquery_rewrite_query")
}

/// The rows of `ts_stat` over the result of its query.
pub fn ts_stat(types: &[u32], rows: &[Vec<Datum>], weights: Option<&str>) -> TsResult<Vec<Datum>> {
    if types != [oids::TSVECTOR] {
        return Err(invalid("ts_stat query must return one tsvector column"));
    }
    let mask = weights.map(|w| {
        w.bytes().filter_map(|c| weight_code(c).ok()).fold(0u8, |m, w| m | (1 << w))
    });
    let mut stats: BTreeMap<String, (i32, i32)> = BTreeMap::new();
    for row in rows {
        let Some(Datum::TsVector(v)) = row.first() else { continue };
        for l in v.lexemes() {
            let entries = match mask {
                Some(mask) => l.positions.iter().filter(|p| mask & (1 << weight_of(**p)) != 0).count(),
                None => l.positions.len().max(1),
            };
            if entries == 0 {
                continue;
            }
            let slot = stats.entry(l.word.clone()).or_default();
            slot.0 = slot.0.saturating_add(1);
            slot.1 = slot.1.saturating_add(entries as i32);
        }
    }
    // PostgreSQL walks its lexeme tree from the largest word down.
    Ok(stats
        .into_iter()
        .rev()
        .map(|(word, (docs, entries))| {
            Datum::record(vec![Datum::Text(word), Datum::Int4(docs), Datum::Int4(entries)])
        })
        .collect())
}

/// `ts_rewrite(query, sql)`: the (target, substitute) rows of its query, applied as they are read.
pub struct TsRewriteRows(rewrite::Rewriter);

impl TsRewriteRows {
    /// `types` are the result column types of the rule query.
    pub fn new(base: &Datum, types: &[u32]) -> TsResult<Self> {
        if types != [oids::TSQUERY, oids::TSQUERY] {
            return Err(invalid("ts_rewrite query must return two tsquery columns"));
        }
        Ok(Self(rewrite::Rewriter::new(query(base)?)))
    }

    /// Nothing is left to rewrite, so no further rows are needed.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn apply(&mut self, rows: &[Vec<Datum>]) -> TsResult<()> {
        for row in rows {
            if let [Datum::TsQuery(target), Datum::TsQuery(substitute)] = row.as_slice() {
                self.0.apply(target, substitute, true)?;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> TsResult<Datum> {
        Ok(new_query(self.0.finish()?))
    }
}

pub(super) fn ts_rewrite(args: &[Datum], _: &FuncCtx) -> TsResult<Datum> {
    let (original, target) = (query(&args[0])?, query(&args[1])?);
    // With nothing to look for, the query comes back as it was, not in canonical order.
    if target.root.is_none() {
        return Ok(args[0].clone());
    }
    let mut rewriter = rewrite::Rewriter::new(original);
    rewriter.apply(target, query(&args[2])?, false)?;
    Ok(new_query(rewriter.finish()?))
}
