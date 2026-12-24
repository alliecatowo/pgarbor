//! Recursive-descent PL/pgSQL parser (PG `pl_gram.y`). Produces [`PlFunction`]; SQL fragments are kept
//! as text. Errors carry the BYTE offset of the offending token in the body ([`PlParseError::offset`]);
//! the caller turns it into a statement position.
//!
//! Names are resolved against the routine and its declarations while the body is read ([`super::compile`]),
//! and each check is made where PostgreSQL makes it, so the first error of a body is PostgreSQL's.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, SqlState};
use pgarbor_types::oids;

use super::ast::*;
use super::compile::{self, LabelKind, Namespace, ResultShape, Routine, VarType, Variable};
use super::errcodes;
use super::lex::{tokenize_with, Tok, TokKind};
use crate::legacy_strings;

/// A compile error with the byte offset (in the body) it refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlParseError {
    pub error: PgError,
    /// Byte offset of the error position (the error is reported with a cursor position).
    pub offset: Option<usize>,
    /// The line that `near line N` names (see [`Parser::line_read`]).
    pub line: u32,
    /// Warnings raised before an error that ends the compile.
    pub earlier: Vec<PlParseError>,
}

type PResult<T> = std::result::Result<T, PlParseError>;

fn perr(e: PgError, offset: Option<usize>) -> PlParseError {
    PlParseError { error: e, offset, line: 1, earlier: Vec::new() }
}

/// Words that end a statement list.
const LIST_END: &[&str] = &["end", "else", "elsif", "elseif", "when", "exception"];

/// PL/pgSQL reserved words (pl_reserved_kwlist.h).
pub const RESERVED: &[&str] = &[
    "all", "begin", "by", "case", "declare", "else", "end", "execute", "for", "foreach", "from", "if", "in", "into",
    "loop", "not", "null", "or", "strict", "then", "to", "using", "when", "while",
];

/// Unreserved PL/pgSQL keywords (pl_unreserved_kwlist.h): names, except where a statement or a variable must
/// stand.
const UNRESERVED: &[&str] = &[
    "absolute", "alias", "and", "array", "assert", "backward", "call", "chain", "close", "collate", "column",
    "column_name", "commit", "constant", "constraint", "constraint_name", "continue", "current", "cursor", "datatype",
    "debug", "default", "detail", "diagnostics", "do", "dump", "elseif", "elsif", "errcode", "error", "exception",
    "exit", "fetch", "first", "forward", "get", "hint", "import", "info", "insert", "is", "last", "log", "merge",
    "message", "message_text", "move", "next", "no", "notice", "open", "option", "perform", "pg_context",
    "pg_datatype_name", "pg_exception_context", "pg_exception_detail", "pg_exception_hint", "pg_routine_oid",
    "print_strict_params", "prior", "query", "raise", "relative", "return", "returned_sqlstate", "reverse",
    "rollback", "row_count", "rowtype", "schema", "schema_name", "scroll", "slice", "sqlstate", "stacked", "table",
    "table_name", "type", "use_column", "use_variable", "variable_conflict", "warning",
];

const ERROR_IN_ASSIGNMENT: SqlState = SqlState(*b"22005");

/// What a body is compiled for.
pub struct Compile<'a> {
    pub env: &'a CatalogEnv,
    pub routine: &'a Routine,
    /// Check the syntax of the SQL in the body too, as `CREATE FUNCTION` and `DO` do (PG
    /// `plpgsql_check_syntax`).
    pub check_syntax: bool,
}

/// A variable, or a field of a record variable.
#[derive(Clone, Copy)]
struct Datum {
    var: usize,
    field: bool,
}

/// The variable of a FOR or FOREACH loop. A name that is no variable yet has no targets.
struct LoopVariable {
    name: String,
    targets: Vec<PlTarget>,
    datum: Option<Datum>,
    offset: usize,
}

struct Parser<'a> {
    /// Warnings the body raised (PG `plpgsql.extra_warnings`), in the order they arose.
    warnings: Vec<PlParseError>,
    /// `escape_string_warning` warnings of plain literals by token index, when the body is validated under
    /// `standard_conforming_strings = off` (PG's scanner raises them as it lexes the body).
    lex_marks: HashMap<usize, Vec<PgError>>,
    /// Tokens of SQL expressions: PG checks each expression by lexing it again, so its warnings come twice.
    dup_tokens: RefCell<HashSet<usize>>,
    src: &'a str,
    toks: Vec<Tok>,
    pos: usize,
    env: &'a CatalogEnv,
    shape: ResultShape,
    check_syntax: bool,
    ns: Namespace,
    /// The end of the tokens was read.
    at_end: Cell<bool>,
    /// The line of the declaration or statement PG recorded last, which an error names as `near line N` (PG
    /// `plpgsql_latest_lineno`). It records most statements when they are complete.
    line_read: u32,
}

/// The `escape_string_warning` warnings of each plain literal token of a body, by token index.
fn escape_marks(src: &str, toks: &[Tok]) -> HashMap<usize, Vec<PgError>> {
    let mut marks = HashMap::new();
    for (idx, t) in toks.iter().enumerate() {
        if t.kind != TokKind::Str {
            continue;
        }
        let ws = src.get(t.start..t.end).map(legacy_strings::plain_literal_warnings).unwrap_or_default();
        if !ws.is_empty() {
            marks.insert(idx, ws);
        }
    }
    marks
}

/// Compile the body of a routine.
pub fn compile_body(src: &str, cx: &Compile<'_>) -> std::result::Result<PlFunction, PlParseError> {
    let (toks, lexical) = tokenize_with(src, cx.env.standard_strings());
    let mut ns = Namespace::default();
    ns.push(Some(cx.routine.name.clone()), LabelKind::Block);
    for (names, ty) in &cx.routine.vars {
        let Some((first, others)) = names.split_first() else { continue };
        let idx = ns.add(first, VarType::of(cx.env, *ty));
        for name in others {
            ns.var_mut(idx).name = name.clone();
            ns.alias(name, idx);
        }
    }
    let lex_marks = if cx.check_syntax && !cx.env.standard_strings() && cx.env.escape_string_warning() { escape_marks(src, &toks) } else { HashMap::new() };
    let mut p = Parser {
        warnings: Vec::new(),
        lex_marks,
        dup_tokens: RefCell::default(),
        src,
        toks,
        pos: 0,
        env: cx.env,
        shape: cx.routine.shape,
        check_syntax: cx.check_syntax,
        ns,
        at_end: Cell::new(false),
        line_read: 1,
    };
    let mut parsed = p.parse_function().map_err(|e| PlParseError { line: p.line_read, ..e });
    if let Ok(f) = parsed.as_mut() {
        f.warnings = p.in_token_order(std::mem::take(&mut f.warnings), p.toks.len());
    }
    let mut result = match lexical {
        // PG scans as it parses, so it meets the bad token only when nothing before it is wrong.
        Some((error, offset)) if parsed.is_ok() || p.at_end.get() => Err(perr(error, Some(offset))),
        _ => parsed,
    };
    if let Err(e) = result.as_mut() {
        // The scanner had warned of the literals it read: those up to where the parser stopped.
        let others = std::mem::take(&mut p.warnings);
        e.earlier = p.in_token_order(others, p.pos + 1);
    }
    result
}

impl<'a> Parser<'a> {
    fn parse_function(&mut self) -> PResult<PlFunction> {
        let options = self.parse_directives()?;
        let label = self.opt_label()?;
        let block = self.parse_block(label)?;
        // Optional trailing semicolon, then end of input.
        if self.at_op(";") {
            self.pos += 1;
        }
        if self.peek().is_some() {
            return Err(self.syntax_here());
        }
        Ok(PlFunction { options, block, warnings: std::mem::take(&mut self.warnings) })
    }

    fn peek(&self) -> Option<&Tok> {
        let t = self.toks.get(self.pos);
        if t.is_none() {
            self.at_end.set(true);
        }
        t
    }
    fn peek_at(&self, k: usize) -> Option<&Tok> {
        self.toks.get(self.pos + k)
    }
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }
    fn at_word(&self, w: &str) -> bool {
        self.peek().is_some_and(|t| t.is_word(w))
    }
    fn at_op(&self, o: &str) -> bool {
        self.peek().is_some_and(|t| t.is_op(o))
    }
    fn eof_offset(&self) -> usize {
        self.src.len()
    }

    /// `syntax error at or near "tok"` (or `at end of input`).
    fn syntax_at(&self, offset: usize, tok: Option<&Tok>) -> PlParseError {
        let msg = match tok {
            Some(t) => format!("syntax error at or near \"{}\"", &self.src[t.start..t.end]),
            None => "syntax error at end of input".to_string(),
        };
        perr(PgError::new(SqlState::SYNTAX_ERROR, msg), Some(offset))
    }
    fn syntax_here(&self) -> PlParseError {
        match self.peek() {
            Some(t) => self.syntax_at(t.start, Some(t)),
            None => self.syntax_at(self.eof_offset(), None),
        }
    }
    /// A plain message error at the current token (`yyerror(msg)`: `msg at or near "tok"`).
    fn msg_here(&self, msg: &str) -> PlParseError {
        match self.peek() {
            Some(t) => perr(
                PgError::new(SqlState::SYNTAX_ERROR, format!("{msg} at or near \"{}\"", &self.src[t.start..t.end])),
                Some(t.start),
            ),
            None => perr(PgError::new(SqlState::SYNTAX_ERROR, format!("{msg} at end of input")), Some(self.eof_offset())),
        }
    }
    fn msg_at_tok(&self, msg: &str, t: &Tok) -> PlParseError {
        perr(
            PgError::new(SqlState::SYNTAX_ERROR, format!("{msg} at or near \"{}\"", &self.src[t.start..t.end])),
            Some(t.start),
        )
    }

    fn expect_word(&mut self, w: &str) -> PResult<Tok> {
        match self.peek() {
            Some(t) if t.is_word(w) => {
                let t = t.clone();
                self.pos += 1;
                Ok(t)
            }
            _ => Err(self.syntax_here()),
        }
    }
    fn expect_op(&mut self, o: &str) -> PResult<Tok> {
        match self.peek() {
            Some(t) if t.is_op(o) => {
                let t = t.clone();
                self.pos += 1;
                Ok(t)
            }
            _ => Err(self.syntax_here()),
        }
    }
    fn expect_semi(&mut self) -> PResult<()> {
        self.expect_op(";").map(|_| ())
    }

    /// An error without a cursor position.
    fn nopos(&self, e: PgError) -> PlParseError {
        perr(e, None)
    }

    fn line(&self) -> u32 {
        self.peek().map(|t| t.line).unwrap_or_else(|| self.toks.last().map(|t| t.line).unwrap_or(1))
    }

    /// `#variable_conflict ...` / `#print_strict_params on|off` at the start of the body.
    fn parse_directives(&mut self) -> PResult<PlOptions> {
        let mut o = PlOptions::default();
        while self.at_op("#") {
            let hash = self.next();
            let name = self.next().filter(|t| t.kind == TokKind::Word);
            match name.as_ref().map(|t| t.text.as_str()) {
                Some("variable_conflict") => {
                    let v = self.next();
                    o.variable_conflict = match v.as_ref().map(|t| t.text.as_str()) {
                        Some("error") => Some(VarConflict::Error),
                        Some("use_variable") => Some(VarConflict::UseVariable),
                        Some("use_column") => Some(VarConflict::UseColumn),
                        _ => return Err(self.syntax_here()),
                    };
                }
                Some("print_strict_params") => {
                    let v = self.next().filter(|t| t.is_ident()).ok_or_else(|| self.syntax_here())?;
                    o.print_strict_params = match v.text.as_str() {
                        "on" => Some(true),
                        "off" => Some(false),
                        other => {
                            return Err(self.nopos(PgError::internal(format!("unrecognized print_strict_params option {other}"))))
                        }
                    };
                }
                _ => {
                    let at = hash.map(|t| t.start).unwrap_or(0);
                    return Err(perr(PgError::new(SqlState::SYNTAX_ERROR, "syntax error"), Some(at)));
                }
            }
        }
        Ok(o)
    }

    /// `<<label>>`.
    fn opt_label(&mut self) -> PResult<Option<String>> {
        if !self.at_op("<<") {
            return Ok(None);
        }
        self.pos += 1;
        let name = match self.next() {
            Some(t) if t.is_ident() => t.text,
            _ => return Err(self.syntax_here()),
        };
        self.expect_op(">>")?;
        Ok(Some(name))
    }

    /// `[DECLARE decls] BEGIN stmts [EXCEPTION handlers] END [label]` (the `;` is read by the caller for
    /// nested blocks).
    fn parse_block(&mut self, label: Option<String>) -> PResult<PlBlock> {
        let line = self.line();
        let mut decls = Vec::new();
        self.ns.push(label.clone(), LabelKind::Block);
        if self.at_word("declare") {
            self.pos += 1;
            self.parse_decls(&mut decls)?;
        }
        if !self.at_word("begin") {
            return Err(self.syntax_here());
        }
        self.pos += 1;
        // `BEGIN;` is a syntax error at the semicolon (PG: proc_sect cannot start with ';').
        let body = self.parse_stmts()?;
        let mut handlers = None;
        if self.at_word("exception") {
            self.line_read = self.line();
            self.pos += 1;
            for name in ["sqlstate", "sqlerrm"] {
                let idx = self.ns.add(name, VarType { oid: oids::TEXT, record: false });
                self.ns.var_mut(idx).constant = true;
            }
            handlers = Some(self.parse_handlers()?);
        }
        self.expect_word("end")?;
        self.check_end_label(&label)?;
        self.ns.pop();
        Ok(PlBlock { label, decls, body, handlers, line })
    }

    /// Optional end label after END / END LOOP; must match the block label.
    fn check_end_label(&mut self, label: &Option<String>) -> PResult<()> {
        let end = self.read_end_label();
        Self::match_end_label(label, end)
    }

    fn read_end_label(&mut self) -> Option<Tok> {
        let t = self.peek().filter(|t| Self::is_name(t)).cloned()?;
        self.pos += 1;
        Some(t)
    }

    fn match_end_label(label: &Option<String>, end: Option<Tok>) -> PResult<()> {
        let Some(t) = end else { return Ok(()) };
        match label {
            None => Err(perr(
                PgError::new(SqlState::SYNTAX_ERROR, format!("end label \"{}\" specified for unlabeled block", t.text)),
                Some(t.start),
            )),
            Some(l) if *l != t.text => Err(perr(
                PgError::new(SqlState::SYNTAX_ERROR, format!("end label \"{}\" differs from block's label \"{}\"", t.text, l)),
                Some(t.start),
            )),
            Some(_) => Ok(()),
        }
    }

    /// PG `decl_varname`: a name that an enclosing block or the parameters already declare is shadowed;
    /// the extra check makes that an error or a warning.
    fn check_shadow(&mut self, t: &Tok) -> PResult<()> {
        if self.ns.lookup(std::slice::from_ref(&t.text)).is_none() {
            return Ok(());
        }
        let shadow = |sev| {
            perr(
                PgError::new(
                    SqlState::from_code("42712").unwrap_or(SqlState::SYNTAX_ERROR),
                    format!("variable \"{}\" shadows a previously defined variable", t.text),
                )
                .with_severity(sev),
                Some(t.start),
            )
        };
        if self.env.plpgsql_extra_errors() & CatalogEnv::XCHECK_SHADOWVAR != 0 {
            return Err(shadow(pgarbor_common::Severity::Error));
        }
        if self.env.plpgsql_extra_warnings() & CatalogEnv::XCHECK_SHADOWVAR != 0 {
            self.warnings.push(shadow(pgarbor_common::Severity::Warning));
        }
        Ok(())
    }

    fn parse_decls(&mut self, decls: &mut Vec<PlDecl>) -> PResult<()> {
        loop {
            let Some(t) = self.peek().cloned() else {
                return Err(self.syntax_here());
            };
            if t.is_word("begin") {
                return Ok(());
            }
            if t.is_word("declare") {
                self.pos += 1;
                continue;
            }
            if t.is_op("<<") {
                return Err(self.error_at(
                    SqlState::SYNTAX_ERROR,
                    "block label must be placed before DECLARE, not after",
                    t.start,
                ));
            }
            if !Self::is_name(&t) {
                return Err(self.syntax_here());
            }
            self.pos += 1;
            let name = t.text.clone();
            let line = t.line;
            self.line_read = line;
            if self.ns.declared_here(&name) {
                return Err(self.msg_at_tok("duplicate declaration", &t));
            }
            self.check_shadow(&t)?;
            // ALIAS FOR
            if self.at_word("alias") {
                self.pos += 1;
                self.expect_word("for")?;
                let at = self.pos;
                let Some(target) = self.name_at(at) else { return Err(self.syntax_here()) };
                let var = match self.ns.lookup(&target) {
                    Some((var, used)) if used == target.len() => var,
                    _ => {
                        let message = format!("variable \"{}\" does not exist", target.join("."));
                        return Err(self.error_at(SqlState::UNDEFINED_OBJECT, message, self.toks[at].start));
                    }
                };
                self.pos += 2 * target.len() - 1;
                self.expect_semi()?;
                self.ns.alias(&name, var);
                decls.push(PlDecl::Alias { name, target, line });
                continue;
            }
            // [NO] SCROLL CURSOR / CURSOR
            let mut scroll = None;
            if self.at_word("no") && self.peek_at(1).is_some_and(|t| t.is_word("scroll")) {
                self.pos += 2;
                scroll = Some(false);
            } else if self.at_word("scroll") {
                self.pos += 1;
                scroll = Some(true);
            }
            if self.at_word("cursor") {
                self.pos += 1;
                let mut args = Vec::new();
                let mut params = Vec::new();
                self.ns.push(Some(name.clone()), LabelKind::Other);
                if self.at_op("(") {
                    self.pos += 1;
                    loop {
                        let arg = match self.next() {
                            Some(a) if Self::is_name(&a) => a,
                            _ => {
                                self.pos -= 1;
                                return Err(self.syntax_here());
                            }
                        };
                        if self.ns.declared_here(&arg.text) {
                            return Err(self.msg_at_tok("duplicate declaration", &arg));
                        }
                        self.check_shadow(&arg)?;
                        self.line_read = arg.line;
                        let (ty, var_type) = self.read_type()?;
                        self.check_type(&arg.text, var_type)?;
                        self.ns.add(&arg.text, var_type);
                        params.push(arg.text.clone());
                        args.push((arg.text, ty));
                        if self.at_op(",") {
                            self.pos += 1;
                            continue;
                        }
                        self.expect_op(")")?;
                        break;
                    }
                }
                if !(self.at_word("for") || self.at_word("is")) {
                    return Err(self.syntax_here());
                }
                self.pos += 1;
                let query = self.read_statement()?;
                self.ns.pop();
                let idx = self.ns.add(&name, VarType { oid: oids::REFCURSOR, record: false });
                self.ns.var_mut(idx).cursor = Some(params);
                decls.push(PlDecl::Cursor { name, scroll, args, query, line });
                continue;
            }
            if scroll.is_some() {
                return Err(self.syntax_here());
            }
            let mut constant = false;
            if self.at_word("constant") {
                self.pos += 1;
                constant = true;
            }
            let (ty, var_type) = self.read_type()?;
            let mut collate = None;
            let collate_at = self.peek().map_or(self.eof_offset(), |t| t.start);
            if self.at_word("collate") {
                self.pos += 1;
                let Some(names) = self.name_at(self.pos) else { return Err(self.syntax_here()) };
                self.pos += 2 * names.len() - 1;
                let (schema, collation) = match names.as_slice() {
                    [name] => (None, name),
                    [schema, name] => (Some(schema.as_str()), name),
                    [database, schema, name] => {
                        let current = self.env.snapshot().database(self.env.database()).map(|db| db.name.as_str());
                        if current != Some(database.as_str()) {
                            let message = format!("cross-database references are not implemented: {}", names.join("."));
                            return Err(self.nopos(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)));
                        }
                        (Some(schema.as_str()), name)
                    }
                    _ => return Err(self.syntax_here()),
                };
                self.env.collation_oid(schema, collation).map_err(|e| self.nopos(e))?;
                collate = Some((schema.map(str::to_owned), collation.clone()));
            }
            let mut not_null = false;
            let not_null_at = self.peek().map_or(self.eof_offset(), |t| t.start);
            if self.at_word("not") {
                self.pos += 1;
                self.expect_word("null")?;
                not_null = true;
            }
            let mut default = None;
            if self.at_op(":=") || self.at_op("=") || self.at_word("default") {
                self.pos += 1;
                default = Some(self.read_expr(&[";"], ";")?.0);
            } else {
                self.expect_semi()?;
            }
            if collate.is_some() {
                compile::check_collatable(self.env, var_type).map_err(|e| perr(e, Some(collate_at)))?;
            }
            self.check_type(&name, var_type)?;
            let idx = self.ns.add(&name, var_type);
            self.ns.var_mut(idx).constant = constant;
            if not_null && default.is_none() {
                let message = format!("variable \"{name}\" must have a default value, since it's declared NOT NULL");
                return Err(self.error_at(SqlState::NULL_VALUE_NOT_ALLOWED, message, not_null_at));
            }
            decls.push(PlDecl::Var { name, constant, ty, collate, not_null, default, line, offset: t.start });
        }
    }

    fn check_type(&self, name: &str, ty: VarType) -> PResult<()> {
        compile::check_variable_type(self.env, name, ty).map_err(|e| self.nopos(e))
    }

    /// Read a data type (PG `read_datatype`).
    fn read_type(&mut self) -> PResult<(PlType, VarType)> {
        let start_pos = self.pos;
        // name%TYPE / name%ROWTYPE, with an optional array decoration.
        if let Some(name) = self.name_at(self.pos) {
            let after = self.pos + 2 * name.len() - 1;
            let word = |w: &str| self.toks.get(after + 1).is_some_and(|t| t.is_word(w));
            if self.toks.get(after).is_some_and(|t| t.is_op("%")) && (word("type") || word("rowtype")) {
                let is_row = word("rowtype");
                self.pos = after + 2;
                let offset = self.toks[start_pos].start;
                let found = if is_row { compile::row_type(self.env, &name) } else { self.type_of_name(&name) };
                let mut found = found.map_err(|e| self.nopos(e))?;
                let array = self.read_array_decoration()?;
                if array {
                    found = compile::array_of(self.env, found).map_err(|e| self.nopos(e))?;
                }
                let ty = match (is_row, array) {
                    (false, _) => PlType::VarType { name, array, offset },
                    (true, false) => PlType::RowType { name, offset },
                    (true, true) => {
                        let quoted: Vec<String> = name.iter().map(|n| format!("\"{}\"", n.replace('"', "\"\""))).collect();
                        PlType::Named(PlSql { text: format!("{}[]", quoted.join(".")), offset })
                    }
                };
                return Ok((ty, found));
            }
        }
        let mut depth = 0i32;
        loop {
            let Some(t) = self.peek() else {
                let message = if depth != 0 { "mismatched parentheses" } else { "incomplete data type declaration" };
                return Err(self.msg_here(message));
            };
            let ends = t.is_op(";") || t.is_op("=") || t.is_op(":=") || t.is_word("collate") || t.is_word("not") || t.is_word("default");
            if ends || (depth == 0 && (t.is_op(",") || t.is_op(")"))) {
                break;
            }
            if t.is_op("(") {
                depth += 1;
            } else if t.is_op(")") {
                depth -= 1;
            }
            self.pos += 1;
        }
        if self.pos == start_pos {
            return Err(self.msg_here("missing data type declaration"));
        }
        let start = self.toks[start_pos].start;
        let text = self.src[start..self.toks[self.pos - 1].end].to_string();
        let found = compile::named_type(self.env, &text).map_err(|mut e| {
            let chars = match e.position.take() {
                Some(p) => (p as usize).saturating_sub(1),
                None if e.message.ends_with("at end of input") => text.chars().count(),
                None => 0,
            };
            let at = start + text.char_indices().nth(chars).map_or(text.len(), |(i, _)| i);
            if let Some(t) = self.toks.iter().find(|t| t.start == at && e.message.starts_with("syntax error at or near")) {
                e.message = format!("syntax error at or near \"{}\"", &self.src[t.start..t.end]);
            }
            perr(e, Some(at))
        })?;
        Ok((PlType::Named(PlSql { text, offset: start }), found))
    }

    /// `ARRAY`, `[n]`, `[]` after `%TYPE`.
    fn read_array_decoration(&mut self) -> PResult<bool> {
        let mut array = false;
        if self.at_word("array") {
            self.pos += 1;
            array = true;
        }
        while self.at_op("[") {
            array = true;
            self.pos += 1;
            if self.peek().is_some_and(|t| t.kind == TokKind::Number) {
                self.pos += 1;
            }
            if !self.at_op("]") {
                return Err(self.msg_here("syntax error, expected \"]\""));
            }
            self.pos += 1;
        }
        Ok(array)
    }

    /// `variable%TYPE`, else `table.column%TYPE`.
    fn type_of_name(&self, name: &[String]) -> pgarbor_common::Result<VarType> {
        if let Some((var, used)) = self.ns.lookup(name).filter(|_| name.len() < 3) {
            if used == name.len() {
                return Ok(self.ns.var(var).ty);
            }
        }
        match name.split_last() {
            Some((column, relation)) if !relation.is_empty() => compile::column_type(self.env, relation, column),
            _ => Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("variable \"{}\" does not exist", name.join(".")),
            )),
        }
    }

    /// Read SQL text up to one of `until` (operators or words) at paren depth 0. Returns the fragment and
    /// the terminator token (consumed). `expected` names the terminator in errors.
    fn read_expr(&mut self, until: &[&str], expected: &str) -> PResult<(PlSql, Tok)> {
        let start = self.pos;
        let read = self.read_construct(until, expected, true)?;
        if self.check_syntax {
            self.dup_tokens.borrow_mut().extend(start..self.pos);
        }
        Ok(read)
    }

    /// The lexer's warnings (see `lex_marks`) with the other warnings, in token order: a token's lexer
    /// warnings come before the warnings that follow it, and an expression's come a second time.
    fn in_token_order(&self, rest: Vec<PlParseError>, read: usize) -> Vec<PlParseError> {
        let mut out = Vec::with_capacity(rest.len());
        let dup = self.dup_tokens.borrow();
        for (idx, tok) in self.toks.iter().enumerate().take(read) {
            let Some(ws) = self.lex_marks.get(&idx) else { continue };
            for _ in 0..(if dup.contains(&idx) { 2 } else { 1 }) {
                out.extend(ws.iter().map(|w| PlParseError { error: w.clone(), offset: Some(tok.start), line: tok.line, earlier: Vec::new() }));
            }
        }
        out.extend(rest);
        out.sort_by_key(|w| w.offset);
        out
    }

    fn read_construct(&mut self, until: &[&str], expected: &str, is_expr: bool) -> PResult<(PlSql, Tok)> {
        let start_pos = self.pos;
        let mut depth = 0i32;
        loop {
            let Some(t) = self.peek().cloned() else {
                if depth != 0 {
                    return Err(self.msg_here("mismatched parentheses"));
                }
                let what = if is_expr { "expression" } else { "statement" };
                return Err(perr(
                    PgError::new(SqlState::SYNTAX_ERROR, format!("missing \"{expected}\" at end of SQL {what}")),
                    Some(self.eof_offset()),
                ));
            };
            if depth == 0 && until.iter().any(|u| t.is_op(u) || t.is_word(u)) {
                break;
            }
            if t.is_op("(") || t.is_op("[") {
                depth += 1;
            } else if t.is_op(")") || t.is_op("]") {
                depth -= 1;
                if depth < 0 {
                    return Err(self.msg_at_tok("mismatched parentheses", &t));
                }
            } else if t.is_op(";") {
                if depth != 0 {
                    return Err(self.msg_at_tok("mismatched parentheses", &t));
                }
                let what = if is_expr { "expression" } else { "statement" };
                return Err(perr(
                    PgError::new(SqlState::SYNTAX_ERROR, format!("missing \"{expected}\" at end of SQL {what}")),
                    Some(t.start),
                ));
            }
            self.pos += 1;
        }
        let term = self.next().ok_or_else(|| self.syntax_here())?;
        if self.pos - 1 == start_pos {
            let msg = if is_expr { "missing expression" } else { "missing SQL statement" };
            return Err(self.msg_at_tok(msg, &term));
        }
        let start = self.toks[start_pos].start;
        let end = self.toks[self.pos - 2].end;
        let sql = PlSql { text: self.src[start..end].to_string(), offset: start };
        if is_expr {
            self.check_expression(&sql, start_pos, self.pos - 1)?;
        }
        Ok((sql, term))
    }

    /// SQL statement text up to `;` (consumed).
    fn read_statement(&mut self) -> PResult<PlSql> {
        let sql = self.read_construct(&[";"], ";", false)?.0;
        self.check_sql("", &sql)?;
        Ok(sql)
    }

    /// The syntax of an expression, made of the tokens `from..to` (PG's grammar for `PLpgSQL_Expr`: a SELECT
    /// without the word, a set operation or INTO).
    fn check_expression(&self, sql: &PlSql, from: usize, to: usize) -> PResult<()> {
        if !self.check_syntax {
            return Ok(());
        }
        let mut depth = 0i32;
        let refused = (from..to).find(|&i| {
            let t = &self.toks[i];
            match t.text.as_str() {
                "(" | "[" if t.kind == TokKind::Op => depth += 1,
                ")" | "]" if t.kind == TokKind::Op => depth -= 1,
                "union" | "intersect" | "except" | "into" if depth == 0 && t.kind == TokKind::Word => {
                    return i == from || !(self.toks[i - 1].is_op(".") || self.toks[i - 1].is_word("as"));
                }
                _ => {}
            }
            false
        });
        let checked = self.check_sql("SELECT ", sql);
        match refused.map(|i| &self.toks[i]) {
            Some(t) if !matches!(&checked, Err(e) if e.offset.is_some_and(|o| o < t.start)) => {
                Err(self.syntax_at(t.start, Some(t)))
            }
            _ => checked,
        }
    }

    /// The syntax of `sql` after `prefix` (PG `check_sql_expr`).
    fn check_sql(&self, prefix: &str, sql: &PlSql) -> PResult<()> {
        self.check_sql_in(prefix, sql, "")
    }

    fn check_sql_in(&self, prefix: &str, sql: &PlSql, suffix: &str) -> PResult<()> {
        if !self.check_syntax {
            return Ok(());
        }
        // PG lexes the text again to check it, with its warnings.
        let end = sql.offset + sql.text.len();
        let checked = self.toks.iter().enumerate().filter(|(_, t)| t.start >= sql.offset && t.start < end);
        self.dup_tokens.borrow_mut().extend(checked.map(|(i, _)| i));
        let Err(mut e) = crate::parser::parse(&format!("{prefix}{}{suffix}", sql.text)) else { return Ok(()) };
        // PostgreSQL has every statement; one PGArbor lacks is refused when it runs.
        if e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED {
            return Ok(());
        }
        let skip = prefix.chars().count() + 1;
        let at = match e.position.take() {
            Some(p) => (p as usize).saturating_sub(skip),
            None if e.message.ends_with("at end of input") => sql.text.chars().count(),
            None => 0,
        };
        let rest = &self.src[sql.offset..];
        let offset = rest.char_indices().nth(at).map_or(rest.len(), |(i, _)| i);
        Err(perr(e, Some(sql.offset + offset)))
    }

    // ------------------------------------------------------------ names

    fn is_name(t: &Tok) -> bool {
        t.kind == TokKind::QuotedIdent || (t.kind == TokKind::Word && !RESERVED.contains(&t.text.as_str()))
    }

    /// The name at token `at`, of up to three parts (PG `plpgsql_yylex`).
    fn name_at(&self, at: usize) -> Option<Vec<String>> {
        let first = self.toks.get(at).filter(|t| Self::is_name(t) || t.kind == TokKind::Param)?;
        let mut names = vec![first.text.clone()];
        while names.len() < 3 && self.toks.get(at + 2 * names.len() - 1).is_some_and(|t| t.is_op(".")) {
            match self.toks.get(at + 2 * names.len()) {
                Some(t) if Self::is_name(t) => names.push(t.text.clone()),
                _ => break,
            }
        }
        Some(names)
    }

    fn datum(&self, names: &[String]) -> Option<Datum> {
        self.ns.lookup(names).map(|(var, used)| Datum { var, field: used < names.len() })
    }

    fn datum_at(&self, at: usize) -> Option<Datum> {
        self.datum(&self.name_at(at)?)
    }

    fn variable(&self, d: Datum) -> &Variable {
        self.ns.var(d.var)
    }

    /// Not a field of a record, but the record.
    fn is_row(&self, d: Datum) -> bool {
        !d.field && self.variable(d).ty.record
    }

    /// PG `current_token_is_not_variable`.
    fn not_a_variable(&self) -> PlParseError {
        let (Some(t), Some(names)) = (self.peek(), self.name_at(self.pos)) else { return self.syntax_here() };
        if names.len() == 1 && t.kind == TokKind::Word && UNRESERVED.contains(&t.text.as_str()) {
            return self.syntax_here();
        }
        self.error_at(SqlState::SYNTAX_ERROR, format!("\"{}\" is not a known variable", names.join(".")), t.start)
    }

    fn error_at(&self, state: SqlState, message: impl Into<String>, offset: usize) -> PlParseError {
        perr(PgError::new(state, message.into()), Some(offset))
    }

    /// The variable or record field at the current token, which `INTO`, `FOR`, ... assign to.
    fn read_variable(&mut self) -> PResult<(PlTarget, Datum)> {
        let names = self.name_at(self.pos);
        let Some((name, d)) = names.and_then(|n| self.datum(&n).map(|d| (n, d))) else {
            return Err(self.not_a_variable());
        };
        let start = self.toks[self.pos].start;
        self.pos += 2 * name.len() - 1;
        let text = self.src[start..self.toks[self.pos - 1].end].to_string();
        Ok((PlTarget { name, subscripts: Vec::new(), text, offset: start }, d))
    }

    fn check_assignable(&self, d: Datum, offset: usize) -> PResult<()> {
        let v = self.variable(d);
        if v.constant {
            let message = format!("variable \"{}\" is declared CONSTANT", v.name);
            return Err(self.error_at(ERROR_IN_ASSIGNMENT, message, offset));
        }
        Ok(())
    }

    /// The variables after a first scalar one that are assigned with it.
    fn read_scalar_list(&mut self, first: PlTarget, d: Datum) -> PResult<Vec<PlTarget>> {
        self.check_assignable(d, first.offset)?;
        let mut targets = vec![first];
        while self.at_op(",") {
            self.pos += 1;
            let (target, d) = self.read_variable()?;
            self.check_assignable(d, target.offset)?;
            if self.is_row(d) {
                let message = format!("\"{}\" is not a scalar variable", target.name.join("."));
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, target.offset));
            }
            targets.push(target);
        }
        Ok(targets)
    }

    /// The simple cursor variable of OPEN, FETCH, MOVE and CLOSE.
    fn read_cursor(&mut self) -> PResult<(String, usize)> {
        let (target, d) = self.read_variable()?;
        if d.field || self.is_row(d) || self.at_op("[") {
            let message = "cursor variable must be a simple variable";
            return Err(self.error_at(SqlState::DATATYPE_MISMATCH, message, target.offset));
        }
        let v = self.variable(d);
        if v.ty.oid != oids::REFCURSOR {
            let message = format!("variable \"{}\" must be of type cursor or refcursor", v.name);
            return Err(self.error_at(SqlState::DATATYPE_MISMATCH, message, target.offset));
        }
        Ok((target.name.join("."), d.var))
    }

    /// The arguments of a bound cursor up to `until` (consumed), without the parentheses (PG
    /// `read_cursor_args`).
    fn read_cursor_args(&mut self, cursor: usize, until: &str) -> PResult<Option<PlSql>> {
        let v = self.ns.var(cursor);
        let (name, params) = (v.name.clone(), v.cursor.clone().unwrap_or_default());
        let at_until = |p: &Self| p.at_op(until) || p.at_word(until);
        let here = self.peek().map_or(self.eof_offset(), |t| t.start);
        if params.is_empty() {
            if self.at_op("(") {
                return Err(self.error_at(SqlState::SYNTAX_ERROR, format!("cursor \"{name}\" has no arguments"), here));
            }
            if !at_until(self) {
                return Err(self.syntax_here());
            }
            self.pos += 1;
            return Ok(None);
        }
        if !self.at_op("(") {
            return Err(self.error_at(SqlState::SYNTAX_ERROR, format!("cursor \"{name}\" has arguments"), here));
        }
        self.pos += 1;
        let first = self.pos;
        let mut given = vec![false; params.len()];
        for n in 0..params.len() {
            let mut param = n;
            let at = self.peek().map_or(self.eof_offset(), |t| t.start);
            let named = self.peek_at(1).is_some_and(|t| t.is_op(":=") || t.is_op("=>"));
            if let Some(t) = self.peek().filter(|t| named && Self::is_name(t)).cloned() {
                param = match params.iter().position(|p| *p == t.text) {
                    Some(i) => i,
                    None => {
                        let message = format!("cursor \"{name}\" has no argument named \"{}\"", t.text);
                        return Err(self.error_at(SqlState::SYNTAX_ERROR, message, t.start));
                    }
                };
                self.pos += 2;
            }
            if std::mem::replace(&mut given[param], true) {
                let message =
                    format!("value for parameter \"{}\" of cursor \"{name}\" specified more than once", params[param]);
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, at));
            }
            let (_, end) = self.read_expr(&[",", ")"], ",\" or \")")?;
            let last = n + 1 == params.len();
            if end.is_op(")") != last {
                let count = if last { "too many" } else { "not enough" };
                let message = format!("{count} arguments for cursor \"{name}\"");
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, end.start));
            }
        }
        if !at_until(self) {
            return Err(self.syntax_here());
        }
        let (start, end) = (self.toks[first].start, self.toks[self.pos - 2].end);
        self.pos += 1;
        Ok(Some(PlSql { text: self.src[start..end].to_string(), offset: start }))
    }

    fn parse_stmts(&mut self) -> PResult<Vec<PlStmt>> {
        pgarbor_common::stack::check().map_err(|e| perr(e, None))?;
        let mut out = Vec::new();
        loop {
            match self.peek() {
                None => return Ok(out),
                Some(t) if t.kind == TokKind::Word && LIST_END.contains(&t.text.as_str()) => return Ok(out),
                _ => {}
            }
            out.push(self.parse_stmt()?);
        }
    }

    fn parse_handlers(&mut self) -> PResult<Vec<PlHandler>> {
        let mut out = Vec::new();
        while self.at_word("when") {
            let line = self.line();
            self.pos += 1;
            let mut conds = Vec::new();
            loop {
                let t = self.next().ok_or_else(|| self.syntax_here())?;
                if t.is_word("sqlstate") {
                    let s = self.next().ok_or_else(|| self.syntax_here())?;
                    if s.kind != TokKind::Str {
                        return Err(self.syntax_at(s.start, Some(&s)));
                    }
                    if s.text.len() != 5 || !s.text.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) {
                        return Err(self.msg_at_tok("invalid SQLSTATE code", &s));
                    }
                    conds.push(PlCondition::SqlState(s.text));
                } else if t.is_word("others") {
                    conds.push(PlCondition::Others);
                } else if t.is_ident() {
                    let lower = t.text.to_ascii_lowercase();
                    let mut found = false;
                    for (n, s) in errcodes::CONDITIONS {
                        if *n == lower {
                            conds.push(PlCondition::SqlState((*s).to_string()));
                            found = true;
                        }
                    }
                    if !found {
                        return Err(self.nopos(PgError::new(
                            SqlState::UNDEFINED_OBJECT,
                            format!("unrecognized exception condition \"{}\"", t.text),
                        )));
                    }
                } else {
                    return Err(self.syntax_at(t.start, Some(&t)));
                }
                if self.at_word("or") {
                    self.pos += 1;
                    continue;
                }
                break;
            }
            self.expect_word("then")?;
            let body = self.parse_stmts()?;
            out.push(PlHandler { conditions: conds, body, line });
        }
        if out.is_empty() {
            return Err(self.syntax_here());
        }
        Ok(out)
    }

    fn parse_stmt(&mut self) -> PResult<PlStmt> {
        let start = self.peek().map(|t| t.start).unwrap_or(0);
        let mut s = self.parse_stmt_inner()?;
        s.offset = start;
        self.line_read = s.line;
        Ok(s)
    }

    fn parse_stmt_inner(&mut self) -> PResult<PlStmt> {
        let t = match self.peek() {
            Some(t) => t.clone(),
            None => return Err(self.syntax_here()),
        };
        let line = t.line;
        let mk = |kind| Ok(PlStmt { kind, line, offset: 0 });
        if t.is_op("<<") {
            let label = self.opt_label()?;
            let nt = self.peek().cloned();
            let nline = nt.as_ref().map(|t| t.line).unwrap_or(line);
            return match nt {
                Some(n) if n.is_word("begin") || n.is_word("declare") => {
                    let b = self.parse_block(label)?;
                    self.expect_semi()?;
                    Ok(PlStmt { kind: PlStmtKind::Block(b), line: nline, offset: 0 })
                }
                Some(n) if n.is_word("loop") || n.is_word("while") || n.is_word("for") || n.is_word("foreach") => {
                    let mut s = self.parse_stmt_with_label(label)?;
                    s.line = nline;
                    Ok(s)
                }
                _ => Err(self.syntax_here()),
            };
        }
        if t.is_op(";") {
            return Err(self.syntax_here());
        }
        if !t.is_ident() && t.kind != TokKind::Param {
            return Err(self.syntax_here());
        }
        if let Some(stmt) = self.try_assignment()? {
            return mk(stmt);
        }
        self.check_statement_word()?;
        let recorded_first = match t.text.as_str() {
            "return" => !self.peek_at(1).is_some_and(|n| n.is_word("next") || n.is_word("query")),
            word => matches!(word, "raise" | "perform" | "call" | "do" | "assert" | "execute" | "exit" | "continue"),
        };
        if recorded_first && t.kind == TokKind::Word {
            self.line_read = line;
        }
        if t.kind == TokKind::QuotedIdent {
            return self.parse_sql_stmt();
        }
        match t.text.as_str() {
            "begin" | "declare" => {
                let b = self.parse_block(None)?;
                self.expect_semi()?;
                mk(PlStmtKind::Block(b))
            }
            "if" => self.parse_if(),
            "case" => self.parse_case(),
            "loop" | "while" | "for" | "foreach" => self.parse_stmt_with_label(None),
            "exit" | "continue" => {
                self.pos += 1;
                let is_continue = t.text == "continue";
                let mut label = None;
                let mut label_at = t.start;
                if let Some(l) = self.peek().filter(|l| Self::is_name(l)).cloned() {
                    self.pos += 1;
                    label_at = l.start;
                    label = Some(l.text);
                }
                let mut cond = None;
                if self.at_word("when") {
                    self.pos += 1;
                    cond = Some(self.read_expr(&[";"], ";")?.0);
                } else {
                    self.expect_semi()?;
                }
                match &label {
                    Some(l) => match self.ns.label(l) {
                        None => {
                            let message =
                                format!("there is no label \"{l}\" attached to any block or loop enclosing this statement");
                            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, label_at));
                        }
                        Some(kind) if is_continue && kind != LabelKind::Loop => {
                            let message = format!("block label \"{l}\" cannot be used in CONTINUE");
                            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, label_at));
                        }
                        Some(_) => {}
                    },
                    None if !self.ns.in_loop() => {
                        let message = if is_continue {
                            "CONTINUE cannot be used outside a loop"
                        } else {
                            "EXIT cannot be used outside a loop, unless it has a label"
                        };
                        return Err(self.error_at(SqlState::SYNTAX_ERROR, message, t.start));
                    }
                    None => {}
                }
                mk(PlStmtKind::Exit { is_continue, label, cond })
            }
            "return" => self.parse_return(),
            "raise" => self.parse_raise(),
            "assert" => {
                self.pos += 1;
                let (cond, term) = self.read_expr(&[",", ";"], ", or ;")?;
                let message = if term.is_op(",") { Some(self.read_expr(&[";"], ";")?.0) } else { None };
                mk(PlStmtKind::Assert { cond, message })
            }
            "perform" => {
                self.pos += 1;
                // PG reads the statement with PERFORM, which stands for SELECT: it may have nothing after it.
                let at = self.peek().map_or(self.eof_offset(), |t| t.start);
                let query = if self.at_op(";") {
                    self.pos += 1;
                    PlSql { text: String::new(), offset: at }
                } else {
                    self.read_construct(&[";"], ";", false)?.0
                };
                self.check_sql("SELECT ", &query)?;
                mk(PlStmtKind::Perform { query })
            }
            "execute" => {
                self.pos += 1;
                let (query, mut term) = self.read_expr(&["into", "using", ";"], "INTO or USING or ;")?;
                let mut into = None;
                let mut using = Vec::new();
                loop {
                    if term.is_word("into") {
                        if into.is_some() {
                            return Err(self.msg_at_tok("syntax error", &term));
                        }
                        let (strict, targets) = self.read_into_targets()?;
                        into = Some((strict, targets));
                        term = self.next().ok_or_else(|| self.syntax_here())?;
                        if !(term.is_word("using") || term.is_op(";")) {
                            return Err(self.syntax_at(term.start, Some(&term)));
                        }
                        continue;
                    }
                    if term.is_word("using") {
                        if !using.is_empty() {
                            return Err(self.msg_at_tok("syntax error", &term));
                        }
                        loop {
                            let (e, t2) = self.read_expr(&[",", ";", "into"], ", or ; or INTO")?;
                            using.push(e);
                            term = t2;
                            if term.is_op(",") {
                                continue;
                            }
                            break;
                        }
                        continue;
                    }
                    break;
                }
                mk(PlStmtKind::DynExecute { query, into, using })
            }
            "get" => self.parse_getdiag(),
            "open" => self.parse_open(),
            "fetch" | "move" => self.parse_fetch(t.text == "move"),
            "close" => {
                self.pos += 1;
                let (cursor, _) = self.read_cursor()?;
                self.expect_semi()?;
                mk(PlStmtKind::Close { cursor })
            }
            "null" => {
                self.pos += 1;
                self.expect_semi()?;
                mk(PlStmtKind::Null)
            }
            "commit" | "rollback" => {
                // PL/pgSQL's own statements: `ROLLBACK TO ...`, `COMMIT PREPARED ...` and `COMMIT WORK` are not.
                self.pos += 1;
                let mut chain = false;
                if self.at_word("and") {
                    self.pos += 1;
                    if self.at_word("no") {
                        self.pos += 1;
                    } else {
                        chain = true;
                    }
                    self.expect_word("chain")?;
                }
                self.expect_semi()?;
                if t.text == "commit" { mk(PlStmtKind::Commit { chain }) } else { mk(PlStmtKind::Rollback { chain }) }
            }
            "call" | "do" => {
                let sql = self.read_statement()?;
                mk(PlStmtKind::ExecSql { sql, into: None, first_word: t.text.clone() })
            }
            _ => self.parse_sql_stmt(),
        }
    }

    /// The statement at the current token is neither an assignment nor one of PL/pgSQL's own: whether it
    /// starts like a SQL statement (PG `stmt_execsql`).
    fn check_statement_word(&self) -> PResult<()> {
        const STATEMENTS: &[&str] = &[
            "assert", "call", "close", "commit", "continue", "do", "exit", "fetch", "get", "import", "insert", "merge",
            "move", "open", "perform", "raise", "return", "rollback",
        ];
        const RESERVED_STATEMENTS: &[&str] = &["begin", "case", "declare", "execute", "for", "foreach", "if", "loop", "null", "while"];
        let Some(t) = self.peek() else { return Err(self.syntax_here()) };
        let word = t.text.as_str();
        if t.kind == TokKind::Word && RESERVED.contains(&word) {
            return if RESERVED_STATEMENTS.contains(&word) { Ok(()) } else { Err(self.syntax_here()) };
        }
        let names = self.name_at(self.pos).unwrap_or_default();
        if names.len() == 1 && t.kind == TokKind::Word && UNRESERVED.contains(&word) {
            return if STATEMENTS.contains(&word) { Ok(()) } else { Err(self.syntax_here()) };
        }
        let after = self.peek_at((2 * names.len()).saturating_sub(1));
        let assigned = after.is_some_and(|a| {
            a.is_op("=") || a.is_op(":=") || a.is_op("[") || (names.len() == 1 && a.is_op("."))
        });
        if assigned && self.datum(&names).is_none() {
            return Err(self.not_a_variable());
        }
        Ok(())
    }

    /// `target [.field|[sub]]* {:= | =} expr ;` when the statement has that shape.
    fn try_assignment(&mut self) -> PResult<Option<PlStmtKind>> {
        let save = self.pos;
        let Some(first) = self.peek().cloned() else { return Ok(None) };
        if !(Self::is_name(&first) || first.kind == TokKind::Param) {
            return Ok(None);
        }
        // Look ahead for the shape without consuming.
        let mut k = self.pos + 1;
        loop {
            match self.toks.get(k) {
                Some(t) if t.is_op(".") => {
                    if self.toks.get(k + 1).is_some_and(|n| n.is_ident()) {
                        k += 2;
                        continue;
                    }
                    return Ok(None);
                }
                Some(t) if t.is_op("[") => {
                    let mut depth = 0;
                    while let Some(t) = self.toks.get(k) {
                        if t.is_op("[") || t.is_op("(") {
                            depth += 1;
                        } else if t.is_op("]") || t.is_op(")") {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        } else if t.is_op(";") {
                            return Ok(None);
                        }
                        k += 1;
                    }
                    k += 1;
                    continue;
                }
                Some(t) if t.is_op(":=") || t.is_op("=") => break,
                _ => return Ok(None),
            }
        }
        let Some(d) = self.datum_at(save) else { return Ok(None) };
        self.check_assignable(d, first.start)?;
        let target = self.read_target()?;
        if !(self.at_op(":=") || self.at_op("=")) {
            self.pos = save;
            return Ok(None);
        }
        self.pos += 1;
        let expr = self.read_expr(&[";"], ";")?.0;
        let end = expr.offset + expr.text.len();
        let full = PlSql { text: self.src[target.offset..end].to_string(), offset: target.offset };
        Ok(Some(PlStmtKind::Assign { target, expr, full }))
    }

    /// `name[.name]*[subscripts]*`.
    fn read_target(&mut self) -> PResult<PlTarget> {
        let first = self.next().ok_or_else(|| self.syntax_here())?;
        let mut name = vec![first.text.clone()];
        let mut end = first.end;
        let mut subscripts = Vec::new();
        loop {
            if self.at_op(".") && self.peek_at(1).is_some_and(|t| t.is_ident()) && subscripts.is_empty() {
                self.pos += 1;
                let t = self.next().ok_or_else(|| self.syntax_here())?;
                end = t.end;
                name.push(t.text);
                continue;
            }
            if self.at_op("[") {
                self.pos += 1;
                // An index, or the bounds of a slice.
                let (e, term) = self.read_construct(&["]"], "]", false)?;
                self.check_sql_in("SELECT v[", &e, "]")?;
                end = term.end;
                subscripts.push(e);
                continue;
            }
            break;
        }
        Ok(PlTarget { name, subscripts, text: self.src[first.start..end].to_string(), offset: first.start })
    }

    /// `[STRICT] target [, target ...]` after INTO.
    fn read_into_targets(&mut self) -> PResult<(bool, Vec<PlTarget>)> {
        let mut strict = false;
        if self.at_word("strict") {
            self.pos += 1;
            strict = true;
        }
        // A row or record is the only target, or none of them.
        let (first, d) = self.read_variable()?;
        if !self.is_row(d) {
            return Ok((strict, self.read_scalar_list(first, d)?));
        }
        self.check_assignable(d, first.offset)?;
        if let Some(comma) = self.peek().filter(|t| t.is_op(",")) {
            let message = "record variable cannot be part of multiple-item INTO list";
            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, comma.start));
        }
        Ok((strict, vec![first]))
    }

    /// A SQL statement up to `;`, with a PL/pgSQL INTO clause cut out (replaced by spaces).
    fn parse_sql_stmt(&mut self) -> PResult<PlStmt> {
        let first = self.peek().cloned().ok_or_else(|| self.syntax_here())?;
        let line = first.line;
        let start = first.start;
        let first_word = first.text.clone();
        let mut depth = 0i32;
        let mut prev: Option<Tok> = None;
        let mut into: Option<(bool, Vec<PlTarget>)> = None;
        let mut into_range: Option<(usize, usize)> = None;
        let mut in_routine = false;
        let mut begin_depth = 0i32;
        let mut idx = 0usize;
        loop {
            let Some(t) = self.peek().cloned() else {
                return Err(perr(
                    PgError::new(SqlState::SYNTAX_ERROR, "unexpected end of function definition at end of input"),
                    Some(self.eof_offset()),
                ));
            };
            if idx == 1 && first_word == "create" && (t.is_word("function") || t.is_word("procedure")) {
                in_routine = true;
            }
            if idx == 3 && first_word == "create" && (t.is_word("function") || t.is_word("procedure")) {
                in_routine = true;
            }
            idx += 1;
            if t.is_op("(") {
                depth += 1;
            } else if t.is_op(")") && depth > 0 {
                depth -= 1;
            }
            if in_routine && depth == 0 {
                if t.is_word("begin") || t.is_word("case") {
                    begin_depth += 1;
                } else if t.is_word("end") && begin_depth > 0 {
                    begin_depth -= 1;
                }
            }
            if t.is_op(";") && depth == 0 && begin_depth == 0 {
                break;
            }
            if t.is_word("into") {
                let skip = prev.as_ref().is_some_and(|p| p.is_word("insert") || p.is_word("merge")) || first_word == "import";
                if !skip {
                    if into.is_some() {
                        return Err(self.msg_at_tok("INTO specified more than once", &t));
                    }
                    self.pos += 1;
                    let targets = self.read_into_targets()?;
                    let end = self.peek().map(|n| n.start).unwrap_or(self.eof_offset());
                    into_range = Some((t.start, end));
                    into = Some(targets);
                    prev = Some(t);
                    continue;
                }
            }
            prev = Some(t);
            self.pos += 1;
        }
        let semi = self.next().ok_or_else(|| self.syntax_here())?;
        let mut text = String::new();
        match into_range {
            Some((a, b)) => {
                text.push_str(&self.src[start..a]);
                text.push_str(&" ".repeat(self.src[a..b].chars().count()));
                text.push_str(&self.src[b..semi.start]);
            }
            None => text.push_str(&self.src[start..semi.start]),
        }
        let sql = PlSql { text: text.trim_end().to_string(), offset: start };
        self.check_sql("", &sql)?;
        Ok(PlStmt { kind: PlStmtKind::ExecSql { sql, into, first_word }, line, offset: 0 })
    }

    fn parse_if(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let mut arms = Vec::new();
        let cond = self.read_expr(&["then"], "THEN")?.0;
        let body = self.parse_stmts()?;
        arms.push((cond, body));
        let mut else_body = None;
        loop {
            if self.at_word("elsif") || self.at_word("elseif") {
                self.pos += 1;
                let c = self.read_expr(&["then"], "THEN")?.0;
                let b = self.parse_stmts()?;
                arms.push((c, b));
                continue;
            }
            if self.at_word("else") {
                self.pos += 1;
                else_body = Some(self.parse_stmts()?);
            }
            break;
        }
        self.expect_word("end")?;
        self.expect_word("if")?;
        self.expect_semi()?;
        Ok(PlStmt { kind: PlStmtKind::If { arms, else_body }, line, offset: 0 })
    }

    fn parse_case(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let expr = if self.at_word("when") { None } else { Some(self.read_expr(&["when"], "WHEN")?.0) };
        if expr.is_some() {
            // read_expr consumed WHEN; step back so the arm loop sees it.
            self.pos -= 1;
        }
        let mut arms = Vec::new();
        while self.at_word("when") {
            self.pos += 1;
            let c = self.read_expr(&["then"], "THEN")?.0;
            let b = self.parse_stmts()?;
            arms.push((c, b));
        }
        let mut else_body = None;
        if self.at_word("else") {
            self.pos += 1;
            else_body = Some(self.parse_stmts()?);
        }
        self.expect_word("end")?;
        self.expect_word("case")?;
        self.expect_semi()?;
        Ok(PlStmt { kind: PlStmtKind::Case { expr, arms, else_body }, line, offset: 0 })
    }

    /// `END LOOP [label];`
    fn end_loop(&mut self, label: &Option<String>) -> PResult<()> {
        self.expect_word("end")?;
        self.expect_word("loop")?;
        let end = self.read_end_label();
        self.expect_semi()?;
        Self::match_end_label(label, end)
    }

    fn parse_stmt_with_label(&mut self, label: Option<String>) -> PResult<PlStmt> {
        self.ns.push(label.clone(), LabelKind::Loop);
        let r = self.parse_stmt_with_label_inner(label);
        self.ns.pop();
        r
    }

    fn parse_stmt_with_label_inner(&mut self, label: Option<String>) -> PResult<PlStmt> {
        let t = self.peek().cloned().ok_or_else(|| self.syntax_here())?;
        let line = t.line;
        self.pos += 1;
        match t.text.as_str() {
            "loop" => {
                let body = self.parse_stmts()?;
                self.end_loop(&label)?;
                Ok(PlStmt { kind: PlStmtKind::Loop { label, body }, line, offset: 0 })
            }
            "while" => {
                let cond = self.read_expr(&["loop"], "LOOP")?.0;
                let body = self.parse_stmts()?;
                self.end_loop(&label)?;
                Ok(PlStmt { kind: PlStmtKind::While { label, cond, body }, line, offset: 0 })
            }
            "for" => self.parse_for(label, line),
            "foreach" => {
                let loop_var = self.read_loop_variable()?;
                let mut slice = 0u32;
                if self.at_word("slice") {
                    self.pos += 1;
                    let n = self.next().ok_or_else(|| self.syntax_here())?;
                    if n.kind != TokKind::Number {
                        return Err(self.syntax_at(n.start, Some(&n)));
                    }
                    slice = n.text.parse().map_err(|_| self.syntax_at(n.start, Some(&n)))?;
                }
                self.expect_word("in")?;
                self.expect_word("array")?;
                let array = self.read_expr(&["loop"], "LOOP")?.0;
                let body = self.parse_stmts()?;
                self.end_loop(&label)?;
                let Some(d) = loop_var.datum else {
                    let message = "loop variable of FOREACH must be a known variable or list of variables";
                    return Err(self.error_at(SqlState::SYNTAX_ERROR, message, loop_var.offset));
                };
                self.check_assignable(d, loop_var.offset)?;
                let targets = loop_var.targets;
                Ok(PlStmt { kind: PlStmtKind::Foreach { label, targets, slice, array, body }, line, offset: 0 })
            }
            _ => Err(self.syntax_at(t.start, Some(&t))),
        }
    }

    /// PG `for_variable`: a variable, a list of scalar ones, or a new name.
    fn read_loop_variable(&mut self) -> PResult<LoopVariable> {
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.line_read = self.line();
        let names = self.name_at(self.pos);
        if let Some(d) = names.as_ref().and_then(|n| self.datum(n)) {
            let (first, _) = self.read_variable()?;
            let name = first.name.join(".");
            let targets = if self.at_op(",") && !self.is_row(d) { self.read_scalar_list(first, d)? } else { vec![first] };
            return Ok(LoopVariable { name, targets, datum: Some(d), offset: at });
        }
        let keyword = self.peek().is_some_and(|t| t.kind == TokKind::Word && UNRESERVED.contains(&t.text.as_str()));
        match names.as_deref() {
            Some([name]) if !keyword && !self.peek_at(1).is_some_and(|t| t.is_op(",")) => {
                self.pos += 1;
                Ok(LoopVariable { name: name.clone(), targets: Vec::new(), datum: None, offset: at })
            }
            _ => Err(self.not_a_variable()),
        }
    }

    /// The variables a loop over rows assigns to.
    fn row_loop_targets(&self, v: LoopVariable, unknown: SqlState) -> PResult<Vec<PlTarget>> {
        let Some(d) = v.datum else {
            let message = "loop variable of loop over rows must be a record variable or list of scalar variables";
            return Err(self.error_at(unknown, message, v.offset));
        };
        self.check_assignable(d, v.offset)?;
        Ok(v.targets)
    }

    fn parse_for(&mut self, label: Option<String>, line: u32) -> PResult<PlStmt> {
        let loop_var = self.read_loop_variable()?;
        self.expect_word("in")?;
        // FOR ... IN EXECUTE
        if self.at_word("execute") {
            self.pos += 1;
            let (query, term) = self.read_expr(&["loop", "using"], "LOOP or USING")?;
            let mut using = Vec::new();
            if term.is_word("using") {
                loop {
                    let (e, t2) = self.read_expr(&[",", "loop"], ", or LOOP")?;
                    using.push(e);
                    if t2.is_op(",") {
                        continue;
                    }
                    break;
                }
            }
            let targets = self.row_loop_targets(loop_var, SqlState::DATATYPE_MISMATCH)?;
            let body = self.parse_stmts()?;
            self.end_loop(&label)?;
            return Ok(PlStmt { kind: PlStmtKind::ForQuery { label, targets, query: PlQuery::Execute { query, using }, body }, line, offset: 0 });
        }
        // FOR r IN cursor_name [(args)] LOOP
        if let Some(d) = self.datum_at(self.pos).filter(|d| !d.field && self.variable(*d).ty.oid == oids::REFCURSOR) {
            let at = self.toks[self.pos].start;
            let (cursor, _) = self.read_variable()?;
            if loop_var.targets.len() > 1 {
                let message = "cursor FOR loop must have only one target variable";
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, loop_var.offset));
            }
            if self.variable(d).cursor.is_none() {
                let message = "cursor FOR loop must use a bound cursor variable";
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, at));
            }
            let args = self.read_cursor_args(d.var, "loop")?;
            let target = loop_var.name;
            self.ns.add(&target, VarType { oid: oids::RECORD, record: true });
            let body = self.parse_stmts()?;
            self.end_loop(&label)?;
            let cursor = cursor.name.join(".");
            return Ok(PlStmt { kind: PlStmtKind::ForCursor { label, target, cursor, args, body }, line, offset: 0 });
        }
        let first_at = self.peek().map_or(self.eof_offset(), |t| t.start);
        let mut reverse = false;
        if self.at_word("reverse") {
            self.pos += 1;
            reverse = true;
        }
        // Integer loop when `..` appears at depth 0 before LOOP.
        let mut k = self.pos;
        let mut depth = 0;
        let mut dotdot = None;
        while let Some(t) = self.toks.get(k) {
            if t.is_op("(") || t.is_op("[") {
                depth += 1;
            } else if t.is_op(")") || t.is_op("]") {
                depth -= 1;
            } else if depth == 0 && (t.is_word("loop") || t.is_op(";")) {
                break;
            } else if depth == 0 && t.is_op("..") {
                dotdot = Some(k);
                break;
            }
            k += 1;
        }
        if dotdot.is_some() {
            let (lower, _) = self.read_expr(&[".."], "..")?;
            let (upper, term) = self.read_expr(&["loop", "by"], "LOOP")?;
            let step = if term.is_word("by") { Some(self.read_expr(&["loop"], "LOOP")?.0) } else { None };
            if loop_var.targets.len() > 1 {
                let message = "integer FOR loop must have only one target variable";
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, loop_var.offset));
            }
            let var = loop_var.name;
            self.ns.add(&var, VarType { oid: oids::INT4, record: false });
            let body = self.parse_stmts()?;
            self.end_loop(&label)?;
            return Ok(PlStmt { kind: PlStmtKind::ForInt { label, var, reverse, lower, upper, step, body }, line, offset: 0 });
        }
        // PG reads the text before it knows that it is no expression.
        let start_pos = self.pos;
        let (query, _) = self.read_construct(&["loop"], "LOOP", false).map_err(|mut e| {
            if e.error.message.ends_with("at end of SQL statement") {
                e.error.message = "missing \"LOOP\" at end of SQL expression".to_string();
            } else if self.pos == start_pos + 1 && e.error.message.starts_with("missing SQL statement") {
                e.error.message = e.error.message.replacen("SQL statement", "expression", 1);
            }
            e
        })?;
        if reverse {
            let message = "cannot specify REVERSE in query FOR loop";
            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, first_at));
        }
        self.check_sql("", &query)?;
        let targets = self.row_loop_targets(loop_var, SqlState::SYNTAX_ERROR)?;
        let body = self.parse_stmts()?;
        self.end_loop(&label)?;
        Ok(PlStmt { kind: PlStmtKind::ForQuery { label, targets, query: PlQuery::Static(query), body }, line, offset: 0 })
    }

    fn parse_return(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.pos += 1;
        let mk = |kind| Ok(PlStmt { kind, line, offset: 0 });
        let shape = self.shape;
        let set_only = |p: &Self, what: &str| {
            let message = format!("cannot use {what} in a non-SETOF function");
            if shape.set { Ok(()) } else { Err(p.error_at(SqlState::DATATYPE_MISMATCH, message, at)) }
        };
        if self.at_word("next") {
            self.pos += 1;
            set_only(self, "RETURN NEXT")?;
            if shape.out {
                self.no_parameter(SqlState::DATATYPE_MISMATCH, "RETURN NEXT cannot have a parameter in function with OUT parameters")?;
                return mk(PlStmtKind::ReturnNext { expr: None });
            }
            let e = self.read_expr(&[";"], ";")?.0;
            return mk(PlStmtKind::ReturnNext { expr: Some(e) });
        }
        if self.at_word("query") {
            self.pos += 1;
            set_only(self, "RETURN QUERY")?;
            if self.at_word("execute") {
                self.pos += 1;
                let (query, term) = self.read_expr(&["using", ";"], "USING or ;")?;
                let mut using = Vec::new();
                if term.is_word("using") {
                    loop {
                        let (e, t2) = self.read_expr(&[",", ";"], ", or ;")?;
                        using.push(e);
                        if t2.is_op(",") {
                            continue;
                        }
                        break;
                    }
                }
                return mk(PlStmtKind::ReturnQuery { query: PlQuery::Execute { query, using } });
            }
            let q = self.read_statement()?;
            return mk(PlStmtKind::ReturnQuery { query: PlQuery::Static(q) });
        }
        let refused = if shape.set {
            Some((SqlState::DATATYPE_MISMATCH, "RETURN cannot have a parameter in function returning set"))
        } else if shape.void && shape.procedure {
            Some((SqlState::SYNTAX_ERROR, "RETURN cannot have a parameter in a procedure"))
        } else if shape.void {
            Some((SqlState::DATATYPE_MISMATCH, "RETURN cannot have a parameter in function returning void"))
        } else if shape.out {
            Some((SqlState::DATATYPE_MISMATCH, "RETURN cannot have a parameter in function with OUT parameters"))
        } else {
            None
        };
        if let Some((state, message)) = refused {
            self.no_parameter(state, message).map_err(|mut e| {
                if shape.set {
                    e.error.hint = Some("Use RETURN NEXT or RETURN QUERY.".to_string());
                }
                e
            })?;
            return mk(PlStmtKind::Return { expr: None });
        }
        let e = self.read_expr(&[";"], ";")?.0;
        mk(PlStmtKind::Return { expr: Some(e) })
    }

    /// The `;` that must follow a RETURN without a value.
    fn no_parameter(&mut self, state: SqlState, message: &str) -> PResult<()> {
        if !self.at_op(";") {
            let at = self.peek().map_or(self.eof_offset(), |t| t.start);
            return Err(self.error_at(state, message, at));
        }
        self.pos += 1;
        Ok(())
    }

    fn parse_raise(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let mut level = RaiseLevel::Exception;
        let mut what = RaiseWhat::Nothing;
        let mut options = Vec::new();
        if self.at_op(";") {
            self.pos += 1;
            return Ok(PlStmt { kind: PlStmtKind::Raise { level, what, options }, line, offset: 0 });
        }
        if let Some(t) = self.peek() {
            let lv = match t.text.as_str() {
                "exception" if t.kind == TokKind::Word => Some(RaiseLevel::Exception),
                "warning" if t.kind == TokKind::Word => Some(RaiseLevel::Warning),
                "notice" if t.kind == TokKind::Word => Some(RaiseLevel::Notice),
                "info" if t.kind == TokKind::Word => Some(RaiseLevel::Info),
                "log" if t.kind == TokKind::Word => Some(RaiseLevel::Log),
                "debug" if t.kind == TokKind::Word => Some(RaiseLevel::Debug),
                _ => None,
            };
            if let Some(l) = lv {
                level = l;
                self.pos += 1;
            }
        }
        let t = self.peek().cloned().ok_or_else(|| self.msg_here("unexpected end of function definition"))?;
        let mut term_is_using = false;
        if t.kind == TokKind::Str {
            self.pos += 1;
            let format = t.text.clone();
            let mut args = Vec::new();
            let mut tok = self.next().ok_or_else(|| self.syntax_here())?;
            if !(tok.is_op(",") || tok.is_op(";") || tok.is_word("using")) {
                return Err(self.syntax_at(tok.start, Some(&tok)));
            }
            while tok.is_op(",") {
                let (e, t2) = self.read_expr(&[",", ";", "using"], ", or ; or USING")?;
                args.push(e);
                tok = t2;
            }
            term_is_using = tok.is_word("using");
            // check_raise_parameters
            let mut expected = 0usize;
            let b = format.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' {
                    if b.get(i + 1) == Some(&b'%') {
                        i += 1;
                    } else {
                        expected += 1;
                    }
                }
                i += 1;
            }
            if expected < args.len() {
                return Err(self.nopos(PgError::new(SqlState::SYNTAX_ERROR, "too many parameters specified for RAISE")));
            }
            if expected > args.len() {
                return Err(self.nopos(PgError::new(SqlState::SYNTAX_ERROR, "too few parameters specified for RAISE")));
            }
            what = RaiseWhat::Format { format, args };
        } else if t.is_word("using") {
            self.pos += 1;
            term_is_using = true;
        } else {
            self.pos += 1;
            if t.is_word("sqlstate") {
                let s = self.next().ok_or_else(|| self.syntax_here())?;
                if s.kind != TokKind::Str {
                    return Err(self.syntax_at(s.start, Some(&s)));
                }
                if s.text.len() != 5 || !s.text.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()) {
                    return Err(self.msg_at_tok("invalid SQLSTATE code", &s));
                }
                what = RaiseWhat::SqlState(s.text);
            } else if t.kind == TokKind::Word && !RESERVED.contains(&t.text.as_str()) {
                match errcodes::sqlstate_of(&t.text) {
                    Some(code) => what = RaiseWhat::Condition { name: t.text.clone(), sqlstate: code.to_string() },
                    None => {
                        return Err(self.nopos(PgError::new(
                            SqlState::UNDEFINED_OBJECT,
                            format!("unrecognized exception condition \"{}\"", t.text),
                        )))
                    }
                }
            } else {
                return Err(self.syntax_at(t.start, Some(&t)));
            }
            let tok = self.next().ok_or_else(|| self.syntax_here())?;
            if tok.is_word("using") {
                term_is_using = true;
            } else if !tok.is_op(";") {
                return Err(self.syntax_at(tok.start, Some(&tok)));
            }
        }
        if term_is_using {
            loop {
                let o = self.next().ok_or_else(|| self.msg_here("unexpected end of function definition"))?;
                let opt = match o.text.as_str() {
                    "errcode" => RaiseOption::Errcode,
                    "message" => RaiseOption::Message,
                    "detail" => RaiseOption::Detail,
                    "hint" => RaiseOption::Hint,
                    "column" => RaiseOption::Column,
                    "constraint" => RaiseOption::Constraint,
                    "datatype" => RaiseOption::Datatype,
                    "table" => RaiseOption::Table,
                    "schema" => RaiseOption::Schema,
                    _ => return Err(self.msg_at_tok("unrecognized RAISE statement option", &o)),
                };
                let eq = self.next().ok_or_else(|| self.syntax_here())?;
                if !(eq.is_op("=") || eq.is_op(":=")) {
                    return Err(self.msg_at_tok("syntax error, expected \"=\"", &eq));
                }
                let (e, term) = self.read_expr(&[",", ";"], ", or ;")?;
                options.push((opt, e));
                if term.is_op(";") {
                    break;
                }
            }
        }
        Ok(PlStmt { kind: PlStmtKind::Raise { level, what, options }, line, offset: 0 })
    }

    fn parse_getdiag(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.pos += 1;
        let mut stacked = false;
        if self.at_word("current") {
            self.pos += 1;
        } else if self.at_word("stacked") {
            self.pos += 1;
            stacked = true;
        }
        self.expect_word("diagnostics")?;
        let mut items = Vec::new();
        let mut misplaced = None;
        loop {
            let (target, d) = self.read_variable()?;
            if self.is_row(d) || self.at_op("[") {
                let message = format!("\"{}\" is not a scalar variable", target.name.join("."));
                return Err(self.error_at(SqlState::SYNTAX_ERROR, message, target.offset));
            }
            self.check_assignable(d, target.offset)?;
            if !(self.at_op("=") || self.at_op(":=")) {
                return Err(self.syntax_here());
            }
            self.pos += 1;
            let it = self.next().ok_or_else(|| self.syntax_here())?;
            let item = match it.text.as_str() {
                "row_count" => DiagItem::RowCount,
                "pg_context" => DiagItem::PgContext,
                "pg_routine_oid" => DiagItem::PgRoutineOid,
                "returned_sqlstate" => DiagItem::ReturnedSqlstate,
                "message_text" => DiagItem::MessageText,
                "pg_exception_detail" => DiagItem::PgExceptionDetail,
                "pg_exception_hint" => DiagItem::PgExceptionHint,
                "pg_exception_context" => DiagItem::PgExceptionContext,
                "column_name" => DiagItem::ColumnName,
                "constraint_name" => DiagItem::ConstraintName,
                "pg_datatype_name" => DiagItem::PgDatatypeName,
                "table_name" => DiagItem::TableName,
                "schema_name" => DiagItem::SchemaName,
                _ => return Err(self.msg_at_tok("unrecognized GET DIAGNOSTICS item", &it)),
            };
            let stacked_only = !matches!(item, DiagItem::RowCount | DiagItem::PgContext | DiagItem::PgRoutineOid);
            if stacked != stacked_only && misplaced.is_none() {
                misplaced = Some(it.text.to_uppercase());
            }
            items.push((target, item));
            if self.at_op(",") {
                self.pos += 1;
                continue;
            }
            self.expect_semi()?;
            break;
        }
        if let Some(item) = misplaced {
            let area = if stacked { "STACKED" } else { "CURRENT" };
            let message = format!("diagnostics item {item} is not allowed in GET {area} DIAGNOSTICS");
            return Err(self.error_at(SqlState::SYNTAX_ERROR, message, at));
        }
        Ok(PlStmt { kind: PlStmtKind::GetDiag { stacked, items }, line, offset: 0 })
    }

    fn parse_open(&mut self) -> PResult<PlStmt> {
        let line = self.line();
        self.pos += 1;
        let (cursor, var) = self.read_cursor()?;
        if self.ns.var(var).cursor.is_some() {
            let args = self.read_cursor_args(var, ";")?;
            return Ok(PlStmt { kind: PlStmtKind::Open { cursor, scroll: None, query: None, args }, line, offset: 0 });
        }
        let mut scroll = None;
        if self.at_word("no") {
            self.pos += 1;
            // PG also takes NO alone, which then means nothing.
            if self.at_word("scroll") {
                self.pos += 1;
                scroll = Some(false);
            }
        } else if self.at_word("scroll") {
            self.pos += 1;
            scroll = Some(true);
        }
        if self.at_word("for") {
            self.pos += 1;
            if self.at_word("execute") {
                self.pos += 1;
                let (query, term) = self.read_expr(&["using", ";"], "USING or ;")?;
                let mut using = Vec::new();
                if term.is_word("using") {
                    loop {
                        let (e, t2) = self.read_expr(&[",", ";"], ", or ;")?;
                        using.push(e);
                        if t2.is_op(",") {
                            continue;
                        }
                        break;
                    }
                }
                return Ok(PlStmt {
                    kind: PlStmtKind::Open { cursor, scroll, query: Some(PlQuery::Execute { query, using }), args: None },
                    line,
                    offset: 0,
                });
            }
            let q = self.read_statement()?;
            return Ok(PlStmt { kind: PlStmtKind::Open { cursor, scroll, query: Some(PlQuery::Static(q)), args: None }, line, offset: 0 });
        }
        Err(self.msg_here("syntax error, expected \"FOR\""))
    }

    fn parse_fetch(&mut self, is_move: bool) -> PResult<PlStmt> {
        let line = self.line();
        let at = self.peek().map_or(self.eof_offset(), |t| t.start);
        self.pos += 1;
        // Direction (everything through FROM/IN), PG read_fetch_direction.
        let mut direction = FetchDirection::Next;
        let t = self.peek().cloned().ok_or_else(|| self.msg_here("unexpected end of function definition"))?;
        let mut check_from = true;
        let mut many = false;
        let word = if t.kind == TokKind::Word { t.text.as_str() } else { "" };
        let read_count = |p: &mut Parser| -> PResult<PlSql> { Ok(p.read_expr(&["from", "in"], "FROM or IN")?.0) };
        match word {
            "next" => {
                self.pos += 1;
            }
            "prior" => {
                self.pos += 1;
                direction = FetchDirection::Prior;
            }
            "first" => {
                self.pos += 1;
                direction = FetchDirection::First;
            }
            "last" => {
                self.pos += 1;
                direction = FetchDirection::Last;
            }
            "absolute" => {
                self.pos += 1;
                direction = FetchDirection::Absolute(read_count(self)?);
                check_from = false;
            }
            "relative" => {
                self.pos += 1;
                direction = FetchDirection::Relative(read_count(self)?);
                check_from = false;
            }
            "all" => {
                self.pos += 1;
                direction = FetchDirection::ForwardAll;
                many = true;
            }
            "forward" | "backward" => {
                self.pos += 1;
                let fwd = word == "forward";
                if self.at_word("all") {
                    self.pos += 1;
                    direction = if fwd { FetchDirection::ForwardAll } else { FetchDirection::BackwardAll };
                    many = true;
                } else if self.at_word("from") || self.at_word("in") {
                    self.pos += 1;
                    direction = if fwd { FetchDirection::Forward(None) } else { FetchDirection::Backward(None) };
                    check_from = false;
                } else {
                    let n = read_count(self)?;
                    direction = if fwd { FetchDirection::Forward(Some(n)) } else { FetchDirection::Backward(Some(n)) };
                    many = true;
                    check_from = false;
                }
            }
            "from" | "in" => {
                self.pos += 1;
                check_from = false;
            }
            // A variable is the cursor; anything else counts rows.
            _ if self.datum_at(self.pos).is_some() => check_from = false,
            _ => {
                direction = FetchDirection::Forward(Some(read_count(self)?));
                many = true;
                check_from = false;
            }
        }
        if check_from {
            if !(self.at_word("from") || self.at_word("in")) {
                return Err(self.msg_here("expected FROM or IN"));
            }
            self.pos += 1;
        }
        let (cursor, _) = self.read_cursor()?;
        let mut targets = Vec::new();
        if !is_move {
            self.expect_word("into")?;
            if self.at_word("strict") {
                return Err(self.syntax_here());
            }
            targets = self.read_into_targets()?.1;
        }
        self.expect_semi()?;
        if many && !is_move {
            return Err(self.error_at(SqlState::FEATURE_NOT_SUPPORTED, "FETCH statement cannot return multiple rows", at));
        }
        Ok(PlStmt { kind: PlStmtKind::Fetch { cursor, direction, targets, is_move }, line, offset: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compiles `src` as the body of a function with the variables `v integer` and `r record`.
    fn parse_body(src: &str) -> PResult<PlFunction> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("catalog");
        let vars = vec![(vec!["v".to_string()], oids::INT4), (vec!["r".to_string()], oids::RECORD)];
        let routine = Routine { name: "f".to_string(), shape: ResultShape::default(), vars };
        compile_body(src, &Compile { env: &env, routine: &routine, check_syntax: true })
    }

    #[test]
    fn parses_basic_block() {
        let f = parse_body("DECLARE x int := 1; BEGIN x := x + 1; RAISE NOTICE 'x = %', x; RETURN x; END").expect("parse");
        assert_eq!(f.block.decls.len(), 1);
        assert_eq!(f.block.body.len(), 3);
        assert!(matches!(f.block.body[0].kind, PlStmtKind::Assign { .. }));
    }

    #[test]
    fn into_is_cut_out_of_select() {
        let f = parse_body("BEGIN SELECT a INTO STRICT v FROM t; END").expect("parse");
        match &f.block.body[0].kind {
            PlStmtKind::ExecSql { sql, into: Some((true, t)), .. } => {
                assert_eq!(t.len(), 1);
                assert!(sql.text.starts_with("SELECT a "));
                assert!(sql.text.ends_with("FROM t"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn insert_into_is_not_a_target() {
        let f = parse_body("BEGIN INSERT INTO t VALUES (1) RETURNING id INTO v; END").expect("parse");
        assert!(matches!(&f.block.body[0].kind, PlStmtKind::ExecSql { into: Some(_), .. }));
    }

    #[test]
    fn for_loops() {
        let f = parse_body("BEGIN FOR i IN REVERSE 10..1 BY 2 LOOP NULL; END LOOP; FOR r IN SELECT 1 LOOP END LOOP; END").expect("parse");
        assert!(matches!(&f.block.body[0].kind, PlStmtKind::ForInt { reverse: true, step: Some(_), .. }));
        assert!(matches!(&f.block.body[1].kind, PlStmtKind::ForQuery { .. }));
    }

    #[test]
    fn end_label_mismatch() {
        let e = parse_body("<<a>> BEGIN END b").err().expect("error");
        assert!(e.error.message.contains("differs"));
    }

    #[test]
    fn raise_parameter_count() {
        assert!(parse_body("BEGIN RAISE NOTICE '% %', 1; END").is_err());
        assert!(parse_body("BEGIN RAISE NOTICE '%%', 1; END").is_err());
        assert!(parse_body("BEGIN RAISE NOTICE '%', 1; END").is_ok());
    }
}
