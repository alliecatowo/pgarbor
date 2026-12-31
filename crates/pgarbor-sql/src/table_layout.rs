//! Layout of `CREATE TABLE` element lists and `ALTER TABLE ... ADD` definitions (PG gram.y `TableElement`,
//! `columnDef`, `ConstraintElem`, `TableLikeClause`, `PartitionSpec`).
//!
//! sqlparser has no place for `LIKE source [INCLUDING|EXCLUDING ...]` between columns, `OF type`, column
//! `STORAGE` / `COMPRESSION`, the `WITH (...)` of a PRIMARY KEY or UNIQUE constraint, or partition key
//! operator classes, and it gives no position for column clauses. [`extract`] removes those clauses from the
//! tokens and records them, with the position of every element and clause, in a [`TableLayout`] that the
//! binder reads next to the AST (`Binder::table_layout`).
use pgarbor_common::Result;
use sqlparser::ast::{Ident, ObjectName, ObjectNamePart};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Word};

use crate::diag;
use crate::parser_hier::PARTITION_COLUMN_MARKER;
use crate::source::SourceMap;

/// `INCLUDING` / `EXCLUDING` options of a LIKE clause (PG `TableLikeOption`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LikeOptions {
    pub comments: bool,
    pub compression: bool,
    pub constraints: bool,
    pub defaults: bool,
    pub generated: bool,
    pub identity: bool,
    pub indexes: bool,
    pub statistics: bool,
    pub storage: bool,
}

impl LikeOptions {
    /// PG `expandTableLikeClause`: these are copied after the new table exists.
    pub fn copied_later(&self) -> bool {
        self.defaults || self.generated || self.constraints || self.indexes || self.statistics
    }

    fn slot(&mut self, word: &str) -> Option<&mut bool> {
        Some(match word {
            "COMMENTS" => &mut self.comments,
            "COMPRESSION" => &mut self.compression,
            "CONSTRAINTS" => &mut self.constraints,
            "DEFAULTS" => &mut self.defaults,
            "GENERATED" => &mut self.generated,
            "IDENTITY" => &mut self.identity,
            "INDEXES" => &mut self.indexes,
            "STATISTICS" => &mut self.statistics,
            "STORAGE" => &mut self.storage,
            _ => return None,
        })
    }

    fn all(on: bool) -> LikeOptions {
        LikeOptions {
            comments: on,
            compression: on,
            constraints: on,
            defaults: on,
            generated: on,
            identity: on,
            indexes: on,
            statistics: on,
            storage: on,
        }
    }
}

/// `LIKE source [INCLUDING ...]` in a column list.
#[derive(Clone, Debug, PartialEq)]
pub struct LikeClause {
    pub source: ObjectName,
    /// Position of the source name.
    pub pos: u32,
    pub options: LikeOptions,
    /// Number of column definitions written before the clause.
    pub columns_before: usize,
}

/// The attributes written after a constraint that sqlparser has no place for (gram.y
/// `ConstraintAttributeSpec`, `opt_no_inherit`). They are taken out of the statement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConstraintAttrs {
    pub no_inherit: bool,
    pub not_valid: bool,
    /// `ENFORCED` / `NOT ENFORCED` of a CHECK constraint.
    pub enforced: Option<bool>,
}

/// A clause of a column definition, or the constraint of a table element.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Clause {
    /// Position of its first keyword (`CONSTRAINT` when named), PG's `Constraint.location`.
    pub pos: u32,
    /// Position of the constraint keyword after `CONSTRAINT name` (`PRIMARY`, `UNIQUE`, ...). Only table
    /// constraints set it; PG reports some errors there, and not at `pos`.
    pub body_pos: u32,
    /// `WITH (name = value, ...)` of a PRIMARY KEY or UNIQUE constraint, as `name=value`.
    pub index_options: Vec<String>,
    /// `USING INDEX TABLESPACE name` of a constraint with an index.
    pub index_tablespace: Option<String>,
    pub attrs: ConstraintAttrs,
}

/// One column definition or table constraint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableElement {
    pub is_column: bool,
    pub pos: u32,
    /// Position of the column's type name.
    pub type_pos: Option<u32>,
    /// `STORAGE x` / `COMPRESSION x`, folded.
    pub storage: Option<String>,
    pub compression: Option<String>,
    /// Column clauses in written order (one per sqlparser column option); one entry for a constraint.
    pub clauses: Vec<Clause>,
}

/// One item of `PARTITION BY strategy (...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionItem {
    pub pos: u32,
    pub opclass: Option<ObjectName>,
}

/// Kind of a `CREATE DOMAIN` qualifier that `sqlparser` cannot represent directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DomainQualifierKind {
    NotNull,
    Null,
    NotNullNoInherit,
    CheckNoInherit,
    Unique,
    PrimaryKey,
    ForeignKey,
    Exclusion,
    Deferrability,
    Generated,
    Enforceability,
    SecondDefault,
}

/// One extracted `CREATE DOMAIN` qualifier (in source order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainQualifier {
    pub kind: DomainQualifierKind,
    /// Optional `CONSTRAINT name` attached to this qualifier.
    pub name: Option<Ident>,
    /// 1-based char position of the qualifier (or its `CONSTRAINT` keyword when named).
    pub pos: Option<u32>,
}

/// One `ALTER TABLE` identity-column option item (`SET GENERATED ...`, `SET <sequence option>`,
/// or `RESTART [WITH n]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityAlterItem {
    Always,
    ByDefault,
    Increment(String),
    Start(String),
    MinValue(String),
    NoMinValue,
    MaxValue(String),
    NoMaxValue,
    Cache(String),
    Cycle,
    NoCycle,
    Restart(Option<String>),
}

/// Typed payload of an `ALTER TABLE` subcommand rewritten to a placeholder token whose exact
/// [`sqlparser::tokenizer::Span`] keys this entry (preventing collisions with user SQL).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlterOpMarker {
    SetExpression,
    DropExpression { missing_ok: bool },
    DropIdentity { missing_ok: bool },
    /// Raw signed numeric token text (e.g. `"-1"`, `"100"`).
    SetStatistics(String),
    /// Lowercased storage mode (`"plain"`, `"external"`, `"extended"`, `"main"`, `"default"`).
    SetStorage(String),
    /// Compression method name (lowercased if unquoted, verbatim if quoted).
    SetCompression(String),
    IdentityAlter(Vec<IdentityAlterItem>),
    ColumnOptions { reset: bool, items: Vec<String> },
    /// `CLUSTER ON index` (`Some((name, quoted))`) or `SET WITHOUT CLUSTER` (`None`).
    Cluster(Option<(String, bool)>),
    /// `[NO] INHERIT parent`.
    Inherit { inherit: bool, parent: String },
    /// `OF type` (`Some(type_name)`) or `NOT OF` (`None`).
    OfType(Option<String>),
    WithoutOids,
    /// `ALTER CONSTRAINT name ...`.
    AlterConstraint {
        name: String,
        quoted: bool,
        deferrable: Option<bool>,
        initially_deferred: Option<bool>,
        enforced: Option<bool>,
        inherit: Option<bool>,
    },
    /// `SET ACCESS METHOD { name | DEFAULT }` (`None` for `DEFAULT`).
    SetAccessMethod(Option<String>),
    SetTablespace(String),
}

#[path = "table_layout_markers.rs"]
mod markers;
pub use markers::*;

/// A typed `ALTER TABLE` subcommand payload paired with its synthetic placeholder token span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlterOpEntry {
    pub span: sqlparser::tokenizer::Span,
    pub marker: AlterOpMarker,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableLayout {
    /// Columns and constraints in written order, LIKE clauses left out.
    pub elements: Vec<TableElement>,
    pub likes: Vec<LikeClause>,
    /// `OF type_name` with its position.
    pub of_type: Option<(ObjectName, u32)>,
    pub strategy_pos: Option<u32>,
    pub partition_items: Vec<PartitionItem>,
    /// The clauses of CREATE FOREIGN TABLE.
    pub foreign: Option<crate::foreign_table::ForeignClause>,
    /// Non-CHECK qualifiers of `CREATE DOMAIN` (in source order).
    pub domain_qualifiers: Vec<DomainQualifier>,
    /// Typed payloads for `ALTER TABLE` subcommands that `sqlparser` cannot represent directly.
    pub alter_ops: Vec<AlterOpEntry>,
    /// Typed payloads for query/DML rewrite placeholders keyed by exact token `Span`.
    pub syntax_markers: Vec<SyntaxMarkerEntry>,
}

impl TableLayout {
    /// Layout of the `i`-th column definition.
    pub fn column(&self, i: usize) -> Option<&TableElement> {
        self.elements.iter().filter(|e| e.is_column).nth(i)
    }

    /// Layout of the `i`-th table constraint.
    pub fn constraint(&self, i: usize) -> Option<&TableElement> {
        self.elements.iter().filter(|e| !e.is_column).nth(i)
    }

    /// Look up the typed `ALTER TABLE` marker attached to the placeholder token at `span`.
    pub fn alter_op(&self, span: sqlparser::tokenizer::Span) -> Option<&AlterOpMarker> {
        self.alter_ops.iter().find(|e| e.span == span).map(|e| &e.marker)
    }

    /// Look up the typed syntax rewrite marker attached to the placeholder token at `span`.
    pub fn syntax_marker(&self, span: sqlparser::tokenizer::Span) -> Option<&SyntaxMarker> {
        self.syntax_markers.iter().find(|e| e.span == span).map(|e| &e.marker)
    }
}

/// Token cursor over the significant tokens of a statement.
struct Cur<'a> {
    toks: &'a [TokenWithSpan],
    sig: Vec<usize>,
    src: &'a SourceMap,
    remove: Vec<bool>,
}

impl Cur<'_> {
    fn tok(&self, k: usize) -> Option<&Token> {
        self.sig.get(k).map(|&i| &self.toks[i].token)
    }
    fn word(&self, k: usize) -> Option<String> {
        match self.tok(k)? {
            Token::Word(w) if w.quote_style.is_none() => Some(w.value.to_ascii_uppercase()),
            _ => None,
        }
    }
    fn is(&self, k: usize, want: &str) -> bool {
        self.word(k).as_deref() == Some(want)
    }
    fn pos(&self, k: usize) -> u32 {
        self.sig.get(k).and_then(|&i| self.src.char_pos(self.toks[i].span.start)).unwrap_or_else(|| self.src.end_pos())
    }
    fn drop_range(&mut self, from: usize, to: usize) {
        for k in from..to {
            if let Some(&i) = self.sig.get(k) {
                self.remove[i] = true;
            }
        }
    }
    /// 42601 at token `k` (or at the end of the statement).
    fn syntax_error(&self, k: usize) -> pgarbor_common::PgError {
        match self.sig.get(k) {
            Some(&i) if !matches!(self.toks[i].token, Token::EOF) => {
                let start = self.src.byte_offset(self.toks[i].span.start).unwrap_or(0);
                let end = self.src.byte_offset(self.toks[i].span.end).unwrap_or(start);
                diag::syntax_error_near(self.src.slice(start, end), Some(self.pos(k)))
            }
            _ => diag::syntax_error_eof(self.src.end_pos()),
        }
    }
    /// The `word [. word]*` name at `k` and the index after it.
    fn name(&self, mut k: usize) -> Option<(ObjectName, usize)> {
        let ident = |k: usize| match (self.tok(k), self.sig.get(k)) {
            (Some(Token::Word(w)), Some(&i)) => Some(ObjectNamePart::Identifier(Ident {
                value: w.value.clone(),
                quote_style: w.quote_style,
                span: self.toks[i].span,
            })),
            _ => None,
        };
        let mut parts = vec![ident(k)?];
        k += 1;
        while matches!(self.tok(k), Some(Token::Period)) {
            parts.push(ident(k + 1)?);
            k += 2;
        }
        Some((ObjectName(parts), k))
    }
    /// The index after the parenthesis that closes the one at `open`.
    fn after_group(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for k in open..self.sig.len() {
            match self.tok(k) {
                Some(Token::LParen | Token::LBracket) => depth += 1,
                Some(Token::RParen | Token::RBracket) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return k + 1;
                    }
                }
                _ => {}
            }
        }
        self.sig.len()
    }
    /// End of the element starting at `k`: the next `,` or closing parenthesis outside parentheses.
    fn element_end(&self, mut k: usize) -> usize {
        while k < self.sig.len() {
            match self.tok(k) {
                Some(Token::LParen | Token::LBracket) => k = self.after_group(k),
                Some(Token::Comma | Token::RParen | Token::EOF) => break,
                _ => k += 1,
            }
        }
        k
    }
}

#[path = "table_layout_elems.rs"]
mod elems;
use elems::{column_element, constraint_element, like_clause, starts_constraint};

/// Reads `CREATE TABLE` and `ALTER TABLE` statements (module docs); other statements are returned
/// unchanged with no layout.
pub(crate) fn extract(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<(Vec<TokenWithSpan>, Option<TableLayout>)> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let remove = vec![false; toks.len()];
    let mut c = Cur { toks: &toks, sig, src, remove };
    let mut layout = TableLayout::default();
    // Tokens to insert before a token index.
    let mut insert: Vec<(usize, Vec<Token>)> = Vec::new();
    // `[from, to)` token range to move in front of the token index `before`.
    let mut moved: Option<(usize, usize, usize)> = None;
    if c.is(0, "ALTER") && c.is(1, "TABLE") {
        alter_layout(&mut c, &mut layout)?;
    } else if c.is(0, "CREATE") {
        let mut k = 1;
        while matches!(c.word(k).as_deref(), Some("GLOBAL" | "LOCAL" | "TEMP" | "TEMPORARY" | "UNLOGGED")) {
            k += 1;
        }
        if !c.is(k, "TABLE") {
            return Ok((toks, None));
        }
        k += 1;
        if c.is(k, "IF") && c.is(k + 1, "NOT") && c.is(k + 2, "EXISTS") {
            k += 3;
        }
        let Some((_, next)) = c.name(k) else { return Ok((toks, None)) };
        create_layout(&mut c, next, &mut layout, &mut insert, &mut moved)?;
    } else {
        return Ok((toks, None));
    }
    let Cur { remove, .. } = c;
    if insert.is_empty() && moved.is_none() && !remove.contains(&true) {
        return Ok((toks, Some(layout)));
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        for (_, added) in insert.iter().filter(|(at, _)| *at == i) {
            out.extend(added.iter().map(|a| TokenWithSpan::new(a.clone(), t.span)));
        }
        if let Some((from, to, before)) = moved {
            if i == before {
                out.extend(toks[from..to].iter().cloned());
                out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), t.span));
            }
            if (from..to).contains(&i) {
                continue;
            }
        }
        if !remove[i] {
            out.push(t.clone());
        }
    }
    Ok((out, Some(layout)))
}

fn create_layout(
    c: &mut Cur,
    mut k: usize,
    layout: &mut TableLayout,
    insert: &mut Vec<(usize, Vec<Token>)>,
    moved: &mut Option<(usize, usize, usize)>,
) -> Result<()> {
    let mut typed = true;
    if c.is(k, "OF") {
        let (name, next) = c.name(k + 1).ok_or_else(|| c.syntax_error(k + 1))?;
        layout.of_type = Some((name, c.pos(k + 1)));
        c.drop_range(k, next);
        k = next;
        typed = false;
        if !matches!(c.tok(k), Some(Token::LParen)) {
            // sqlparser needs a column list; the columns come from the type.
            if let Some(&i) = c.sig.get(k) {
                insert.push((i, vec![Token::LParen, Token::RParen]));
            }
        }
    }
    if c.is(k, "PARTITION") && c.is(k + 1, "OF") {
        typed = false;
        match c.name(k + 2) {
            Some((_, next)) => k = next,
            None => return Ok(()),
        }
    }
    if matches!(c.tok(k), Some(Token::LParen)) {
        let list_end = c.after_group(k);
        if !typed && layout.of_type.is_some() && list_end == k + 2 {
            return Err(c.syntax_error(k + 1));
        }
        element_list(c, k + 1, typed, layout, insert)?;
        k = list_end;
    }
    // PARTITION BY can follow other clauses (`FOR VALUES ...`, `INHERITS (...)`).
    while k < c.sig.len() {
        if matches!(c.tok(k), Some(Token::LParen)) {
            k = c.after_group(k);
            continue;
        }
        if c.is(k, "AS") {
            break;
        }
        if c.is(k, "PARTITION") && c.is(k + 1, "BY") {
            let start = k;
            k = partition_layout(c, k + 2, layout)?;
            // sqlparser reads `WITH (...)` only in front of `PARTITION BY`.
            if c.is(k, "WITH") && matches!(c.tok(k + 1), Some(Token::LParen)) {
                let end = c.after_group(k + 1);
                *moved = Some((c.sig[k], c.sig[end - 1] + 1, c.sig[start]));
                k = end;
            }
            continue;
        }
        k += 1;
    }
    Ok(())
}

fn element_list(
    c: &mut Cur,
    mut k: usize,
    typed: bool,
    layout: &mut TableLayout,
    insert: &mut Vec<(usize, Vec<Token>)>,
) -> Result<()> {
    let first = k;
    let mut kept = 0usize;
    let mut columns = 0usize;
    // The comma after a kept element, dropped again when only LIKE clauses follow.
    let mut open_comma: Option<usize> = None;
    while k < c.sig.len() && !matches!(c.tok(k), Some(Token::RParen | Token::EOF)) {
        let end = c.element_end(k);
        if end == k {
            // An empty element: sqlparser reports the syntax error.
            return Ok(());
        }
        let has_comma = matches!(c.tok(end), Some(Token::Comma));
        if c.is(k, "LIKE") {
            if !typed {
                return Err(c.syntax_error(k));
            }
            let like = like_clause(c, k, end, columns)?;
            layout.likes.push(like);
            c.drop_range(k, end + usize::from(has_comma));
        } else {
            kept += 1;
            let element = if starts_constraint(c, k) {
                constraint_element(c, k, end)?
            } else {
                columns += 1;
                if !typed && layout.of_type.is_some() {
                    let mut at = k + 1;
                    if c.is(at, "WITH") && c.is(at + 1, "OPTIONS") {
                        c.drop_range(at, at + 2);
                        at += 2;
                    }
                    if let Some(&i) = c.sig.get(at) {
                        insert.push((i, vec![placeholder_type()]));
                    }
                }
                column_element(c, k, end, typed)?
            };
            layout.elements.push(element);
            open_comma = has_comma.then_some(end);
        }
        // The grammar has no trailing comma; check before the cleanup below could remove it.
        if has_comma && matches!(c.tok(end + 1), Some(Token::RParen)) {
            return Err(c.syntax_error(end + 1));
        }
        k = end + usize::from(has_comma);
    }
    if !layout.likes.is_empty() && kept > 0
        && let Some(comma) = open_comma {
            c.drop_range(comma, comma + 1);
        }
    debug_assert!(first <= k);
    Ok(())
}

fn placeholder_type() -> Token {
    Token::Word(Word { value: PARTITION_COLUMN_MARKER.to_string(), quote_style: Some('"'), keyword: Keyword::NoKeyword })
}

/// `strategy (item, ...)` at `k`; returns the index after it.
fn partition_layout(c: &mut Cur, k: usize, layout: &mut TableLayout) -> Result<usize> {
    layout.strategy_pos = Some(c.pos(k));
    if !matches!(c.tok(k + 1), Some(Token::LParen)) {
        return Ok(k + 1);
    }
    let end = c.after_group(k + 1);
    let mut i = k + 2;
    while i + 1 < end {
        let stop = c.element_end(i);
        if stop == i {
            return Ok(end);
        }
        // The key: `( expr )`, a column, or a function call; then COLLATE and the operator class.
        let mut m = if matches!(c.tok(i), Some(Token::LParen)) {
            c.after_group(i)
        } else {
            match c.name(i) {
                Some((_, next)) if matches!(c.tok(next), Some(Token::LParen)) => c.after_group(next),
                Some((_, next)) => next,
                None => stop,
            }
        };
        if c.is(m, "COLLATE") {
            m = c.name(m + 1).map_or(m + 1, |(_, next)| next);
        }
        let mut opclass = None;
        if m < stop
            && let Some((name, next)) = c.name(m)
                && next == stop {
                    opclass = Some(name);
                    c.drop_range(m, stop);
                }
        layout.partition_items.push(PartitionItem { pos: c.pos(i), opclass });
        i = stop + 1;
    }
    Ok(end)
}

/// The definitions of `ALTER TABLE ... ADD ...` actions.
fn alter_layout(c: &mut Cur, layout: &mut TableLayout) -> Result<()> {
    let mut k = 2;
    if c.is(k, "IF") && c.is(k + 1, "EXISTS") {
        k += 2;
    }
    if c.is(k, "ONLY") {
        k += 1;
    }
    let Some((_, next)) = c.name(k) else { return Ok(()) };
    k = next;
    if matches!(c.tok(k), Some(Token::Mul)) {
        k += 1;
    }
    while k < c.sig.len() && !matches!(c.tok(k), Some(Token::EOF)) {
        let end = c.element_end(k);
        if c.is(k, "ADD") {
            let mut at = k + 1;
            let column_word = c.is(at, "COLUMN");
            if !column_word && starts_constraint(c, at) {
                let e = constraint_element(c, at, end)?;
                layout.elements.push(e);
            } else {
                at += usize::from(column_word);
                if c.is(at, "IF") && c.is(at + 1, "NOT") && c.is(at + 2, "EXISTS") {
                    at += 3;
                }
                if at < end {
                    let e = column_element(c, at, end, true)?;
                    layout.elements.push(e);
                }
            }
        }
        k = end + 1;
    }
    Ok(())
}

#[cfg(test)]
#[path = "table_layout_tests.rs"]
mod tests;
