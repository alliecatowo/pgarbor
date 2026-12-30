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

#[path = "parse_expr.rs"]
mod parse_expr;
#[path = "parse_stmt.rs"]
mod parse_stmt;
#[path = "parse_diag.rs"]
mod parse_diag;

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
