//! `pgarbor lsp`: synchronous stdio JSON-RPC 2.0 Language Server for SQL.
//! Works offline using an in-memory PGArbor catalog for `pgarbor-sql` syntax diagnostics and
//! keyword completions, or opens `[FILE]` / `--db FILE` read-only on `--branch` for live
//! schema/table/column/function completions, hover signatures, and full bind diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Write};

use pgarbor::{Database, Datum, PgError, Session, SessionOptions, SqlState, StatementResult};
use serde_json::{json, Value};

use crate::cli::LspArgs;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 32;
const MAX_DOCUMENTS: usize = 128;
const MAX_COMPLETIONS: usize = 200;
const PARSE_ERROR: i64 = -32700;
const METHOD_NOT_FOUND: i64 = -32601;
const KIND_FUNCTION: u64 = 3;
const KIND_FIELD: u64 = 5;
const KIND_CLASS: u64 = 7;
const KIND_INTERFACE: u64 = 8;
const KIND_MODULE: u64 = 9;
const KIND_KEYWORD: u64 = 14;

const FALLBACK_KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "CREATE",
    "TABLE", "VIEW", "INDEX", "ALTER", "DROP", "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "ON",
    "GROUP", "BY", "HAVING", "ORDER", "ASC", "DESC", "LIMIT", "OFFSET", "UNION", "ALL", "DISTINCT",
    "AS", "AND", "OR", "NOT", "NULL", "IS", "IN", "EXISTS", "BETWEEN", "LIKE", "ILIKE", "CASE",
    "WHEN", "THEN", "ELSE", "END", "BEGIN", "COMMIT", "ROLLBACK", "WITH", "RETURNING", "EXPLAIN",
    "ANALYZE", "PRIMARY", "KEY", "FOREIGN", "REFERENCES", "UNIQUE", "CHECK", "DEFAULT",
];

#[derive(Debug, Clone)]
pub struct ColumnEntry { pub name: String, pub data_type: String, pub not_null: bool }
#[derive(Debug, Clone)]
pub struct RelationEntry { pub schema: String, pub name: String, pub kind: String, pub columns: Vec<ColumnEntry> }
impl RelationEntry {
    fn is_system(&self) -> bool { is_system_schema(&self.schema) }
    fn lsp_kind(&self) -> u64 { if matches!(self.kind.as_str(), "v" | "m") { KIND_INTERFACE } else { KIND_CLASS } }
    fn kind_label(&self) -> &'static str {
        match self.kind.as_str() { "r" | "p" => "TABLE", "v" => "VIEW", "m" => "MATERIALIZED VIEW", "f" => "FOREIGN TABLE", "S" => "SEQUENCE", _ => "RELATION" }
    }
}
#[derive(Debug, Clone)]
pub struct FunctionEntry { pub schema: String, pub name: String, pub args: String, pub returns: String, pub kind: String }
impl FunctionEntry { fn is_system(&self) -> bool { is_system_schema(&self.schema) } }
#[derive(Debug, Default, Clone)]
pub struct CatalogIndex { pub keywords: Vec<String>, pub schemas: Vec<String>, pub relations: Vec<RelationEntry>, pub functions: Vec<FunctionEntry> }

fn is_system_schema(name: &str) -> bool {
    name == "pg_catalog" || name == "information_schema" || name.starts_with("pg_toast")
}

impl CatalogIndex {
    pub fn load(session: &mut Session) -> Self {
        let mut keywords: Vec<String> = query_rows(session, "SELECT word FROM pg_catalog.pg_get_keywords() ORDER BY 1")
            .into_iter().filter_map(|mut r| r.pop().map(|w| w.to_ascii_uppercase())).collect();
        if keywords.is_empty() {
            keywords = FALLBACK_KEYWORDS.iter().map(|s| (*s).to_string()).collect();
        }
        keywords.sort();
        keywords.dedup();
        let schemas: Vec<String> = query_rows(
            session, "SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname NOT LIKE 'pg_toast%' ORDER BY 1",
        ).into_iter().filter_map(|mut r| r.pop()).collect();
        let mut rel_map: BTreeMap<(String, String), RelationEntry> = BTreeMap::new();
        for row in query_rows(
            session,
            "SELECT n.nspname, c.relname, c.relkind::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r','p','v','m','f','S') AND n.nspname NOT LIKE 'pg_toast%' ORDER BY 1, 2",
        ) {
            if row.len() >= 3 {
                rel_map.entry((row[0].clone(), row[1].clone())).or_insert_with(|| RelationEntry {
                    schema: row[0].clone(), name: row[1].clone(), kind: row[2].clone(), columns: Vec::new(),
                });
            }
        }
        for row in query_rows(
            session,
            "SELECT n.nspname, c.relname, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull::text \
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE a.attnum > 0 AND NOT a.attisdropped AND c.relkind IN ('r','p','v','m','f') \
               AND n.nspname NOT LIKE 'pg_toast%' ORDER BY 1, 2, a.attnum",
        ) {
            if row.len() >= 5 {
                if let Some(rel) = rel_map.get_mut(&(row[0].clone(), row[1].clone())) {
                    rel.columns.push(ColumnEntry {
                        name: row[2].clone(), data_type: row[3].clone(),
                        not_null: row[4] == "t" || row[4].eq_ignore_ascii_case("true"),
                    });
                }
            }
        }
        let mut functions = Vec::new();
        for row in query_rows(
            session,
            "SELECT n.nspname, p.proname, COALESCE(pg_catalog.pg_get_function_arguments(p.oid), ''), \
                    COALESCE(pg_catalog.pg_get_function_result(p.oid), ''), \
                    CASE p.prokind WHEN 'a' THEN 'AGGREGATE' WHEN 'w' THEN 'WINDOW' WHEN 'p' THEN 'PROCEDURE' ELSE 'FUNCTION' END \
             FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname NOT LIKE 'pg_toast%' ORDER BY 1, 2, 3",
        ) {
            if row.len() >= 5 {
                functions.push(FunctionEntry {
                    schema: row[0].clone(), name: row[1].clone(), args: row[2].clone(),
                    returns: row[3].clone(), kind: row[4].clone(),
                });
            }
        }
        Self { keywords, schemas, relations: rel_map.into_values().collect(), functions }
    }
}

fn query_rows(session: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let out = session.simple_query_raw(sql);
    let _ = session.sync();
    if out.error.is_some() { return Vec::new(); }
    let mut rows_out = Vec::new();
    for stmt in &out.statements {
        if let StatementResult::Rows { columns, rows, .. } = &stmt.result {
            for row in rows {
                rows_out.push(columns.iter().zip(row.iter()).map(|(c, d)| datum_to_text(session, c, d)).collect());
            }
        }
    }
    rows_out
}

fn datum_to_text(session: &Session, col: &pgarbor::ColumnInfo, datum: &Datum) -> String {
    if matches!(datum, Datum::Null) { return String::new(); }
    match crate::render::datum_to_json(session, col, datum) {
        Ok(Value::String(s)) => s,
        Ok(Value::Bool(b)) => if b { "t".to_string() } else { "f".to_string() },
        Ok(Value::Null) | Err(_) => String::new(),
        Ok(other) => other.to_string(),
    }
}

/// Entry point for `pgarbor lsp [FILE] [--db FILE] [--branch <name>]`.
pub fn run(_ctx: &mut Ctx, args: &LspArgs) -> CliResult<Exit> {
    let (db, live_db, branch_name) = if args.file.is_some() || args.db.db.is_some() {
        let path = crate::dispatch::db_path_of(&args.file, &args.db)?;
        let db = open_database(&path, &OpenSpec::read_only())?;
        let branch = resolve_branch(&db, args.branch.as_deref())?;
        (db, true, branch)
    } else {
        let db = Database::in_memory().map_err(CliError::from)?;
        let branch = resolve_branch(&db, args.branch.as_deref())?;
        (db, false, branch)
    };
    let mut session = match db.session(&branch_name, SessionOptions::default()) {
        Ok(s) => s,
        Err(err) => { let _ = db.close(); return Err(CliError::from(err)); }
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let code = serve_io(&mut session, live_db, stdin.lock(), stdout.lock());
    session.close();
    let close_res = db.close().map_err(CliError::from);
    let code = code?;
    close_res?;
    Ok(Exit(code))
}

fn resolve_branch(db: &Database, explicit: Option<&str>) -> CliResult<String> {
    let branches = db.list_branches(false).map_err(CliError::from)?;
    if let Some(name) = explicit {
        return if branches.iter().any(|b| b.name == name) {
            Ok(name.to_string())
        } else {
            Err(CliError::not_found(format!("branch \"{name}\" does not exist")))
        };
    }
    Ok(branches.iter().find(|b| b.is_default).or_else(|| branches.first())
        .map_or_else(|| "main".to_string(), |b| b.name.clone()))
}

/// Read one `Content-Length`-framed LSP message. Returns `Ok(None)` on clean EOF.
pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<String>> {
    use std::io::Read as _;
    let (mut content_length, mut raw_line, mut headers) = (None, Vec::new(), 0usize);
    loop {
        raw_line.clear();
        let n = reader.take((MAX_HEADER_LINE_BYTES + 1) as u64).read_until(b'\n', &mut raw_line)?;
        if n == 0 {
            return if headers == 0 { Ok(None) } else { Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated LSP headers")) };
        }
        if raw_line.len() > MAX_HEADER_LINE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP header line exceeds size limit"));
        }
        let header = String::from_utf8(raw_line.clone()).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "LSP header is not valid UTF-8"))?;
        let trimmed = header.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() { break; }
        headers += 1;
        if headers > MAX_HEADERS { return Err(io::Error::new(io::ErrorKind::InvalidData, "too many LSP headers")); }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let len = val.trim().parse::<usize>().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length"))?;
                if len > MAX_MESSAGE_BYTES { return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP message exceeds size limit")); }
                content_length = Some(len);
            }
        }
    }
    let len = content_length.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header"))?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    String::from_utf8(buf).map(Some).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "LSP body is not valid UTF-8"))
}

/// Write one `Content-Length`-framed JSON-RPC 2.0 message and flush.
pub fn write_message<W: Write>(writer: &mut W, payload: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}
pub struct LspServer<'a> { session: &'a mut Session, live_db: bool, catalog: CatalogIndex, documents: BTreeMap<String, String>, shutdown_requested: bool, exited: bool, exit_code: u8 }

impl<'a> LspServer<'a> {
    pub fn new(session: &'a mut Session, live_db: bool) -> Self {
        let catalog = CatalogIndex::load(session);
        Self { session, live_db, catalog, documents: BTreeMap::new(), shutdown_requested: false, exited: false, exit_code: 0 }
    }

    pub fn handle_raw(&mut self, raw: &str) -> Vec<Value> {
        let msg: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(err) => return vec![json!({"jsonrpc": "2.0", "id": Value::Null, "error": {"code": PARSE_ERROR, "message": format!("parse error: {err}")}})],
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => vec![rpc_result(id, initialize_result())],
            "initialized" => Vec::new(),
            "shutdown" => { self.shutdown_requested = true; vec![rpc_result(id, Value::Null)] }
            "exit" => { self.exited = true; self.exit_code = if self.shutdown_requested { 0 } else { 1 }; Vec::new() }
            "textDocument/didOpen" => self.on_did_open(&params),
            "textDocument/didChange" => self.on_did_change(&params),
            "textDocument/didClose" => self.on_did_close(&params),
            "textDocument/completion" => vec![rpc_result(id, json!({"isIncomplete": false, "items": self.complete(&params)}))],
            "textDocument/hover" => vec![rpc_result(id, self.hover(&params))],
            _ => id.map_or_else(Vec::new, |req_id| vec![json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": METHOD_NOT_FOUND, "message": format!("method not found: {method}")}})]),
        }
    }

    fn store_doc(&mut self, uri: &str, text: String) {
        if !self.documents.contains_key(uri) && self.documents.len() >= MAX_DOCUMENTS { self.documents.pop_first(); }
        self.documents.insert(uri.to_string(), text);
    }

    fn on_did_open(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = params.get("textDocument").and_then(|t| t.get("uri")).and_then(Value::as_str) else { return Vec::new() };
        let text = params["textDocument"].get("text").and_then(Value::as_str).unwrap_or("").to_string();
        let diags = diagnose_document(self.session, self.live_db, &text);
        self.store_doc(uri, text);
        vec![publish_diagnostics(uri, diags)]
    }

    fn on_did_change(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = doc_uri(params) else { return Vec::new() };
        let Some(changes) = params.get("contentChanges").and_then(Value::as_array) else { return Vec::new() };
        let updated = apply_content_changes(self.documents.get(uri).map_or("", String::as_str), changes);
        let diags = diagnose_document(self.session, self.live_db, &updated);
        self.store_doc(uri, updated);
        vec![publish_diagnostics(uri, diags)]
    }

    fn on_did_close(&mut self, params: &Value) -> Vec<Value> {
        let Some(uri) = doc_uri(params) else { return Vec::new() };
        self.documents.remove(uri);
        vec![publish_diagnostics(uri, Vec::new())]
    }

    fn complete(&self, params: &Value) -> Vec<Value> {
        let Some(uri) = doc_uri(params) else { return Vec::new() };
        let text = self.documents.get(uri).map_or("", String::as_str);
        let (line, col) = extract_position(params);
        let (qualifier, prefix) = completion_context(text, position_to_offset(text, line, col));
        complete_from_catalog(&self.catalog, qualifier.as_deref(), prefix)
    }

    fn hover(&self, params: &Value) -> Value {
        let Some(text) = doc_uri(params).and_then(|u| self.documents.get(u)) else { return Value::Null };
        let (line, col) = extract_position(params);
        let Some((qualifier, word, start, end)) = word_at(text, position_to_offset(text, line, col)) else { return Value::Null };
        let Some(markdown) = hover_markdown(&self.catalog, qualifier.as_deref(), word) else { return Value::Null };
        json!({"contents": {"kind": "markdown", "value": markdown}, "range": byte_range_to_lsp(text, start, end)})
    }
}

/// Serve framed LSP JSON-RPC 2.0 requests from `reader` and write responses to `writer`.
pub fn serve_io<R: BufRead, W: Write>(session: &mut Session, live_db: bool, mut reader: R, mut writer: W) -> CliResult<u8> {
    let mut server = LspServer::new(session, live_db);
    while let Some(raw) = read_message(&mut reader).map_err(|e| CliError::io("read LSP message", &e))? {
        for msg in server.handle_raw(&raw) {
            write_message(&mut writer, &msg).map_err(|e| CliError::io("write LSP message", &e))?;
        }
        if server.exited { break; }
    }
    Ok(server.exit_code)
}

fn initialize_result() -> Value {
    json!({
        "capabilities": {
            "textDocumentSync": {"openClose": true, "change": 1},
            "completionProvider": {"triggerCharacters": [".", " "]},
            "hoverProvider": true
        },
        "serverInfo": {"name": "pgarbor-lsp", "version": env!("CARGO_PKG_VERSION")}
    })
}

fn doc_uri(params: &Value) -> Option<&str> { params.get("textDocument")?.get("uri")?.as_str() }
fn rpc_result(id: Option<Value>, result: Value) -> Value { json!({"jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": result}) }
fn publish_diagnostics(uri: &str, diagnostics: Vec<Value>) -> Value {
    json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "diagnostics": diagnostics}})
}

fn extract_position(params: &Value) -> (u32, u32) {
    let p = params.get("position");
    let get = |k| p.and_then(|v| v.get(k)).and_then(Value::as_u64).unwrap_or(0).min(u32::MAX as u64) as u32;
    (get("line"), get("character"))
}

fn is_ident_char(ch: char) -> bool { ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' }

fn ident_start_before(s: &str, allow_dot: bool) -> usize {
    for (idx, ch) in s.char_indices().rev() {
        if !is_ident_char(ch) && !(allow_dot && ch == '.') { return idx + ch.len_utf8(); }
    }
    0
}

fn completion_context(text: &str, offset: usize) -> (Option<String>, &str) {
    let before = text.get(..offset).unwrap_or(text);
    let p_start = ident_start_before(before, false);
    let prefix = &before[p_start..];
    if let Some(after_dot) = before[..p_start].strip_suffix('.') {
        let qual = after_dot[ident_start_before(after_dot, true)..].trim_matches('.');
        if !qual.is_empty() { return (Some(qual.to_string()), prefix); }
    }
    (None, prefix)
}

fn word_at(text: &str, offset: usize) -> Option<(Option<String>, &str, usize, usize)> {
    let clamped = offset.min(text.len());
    let (before, after) = (&text[..clamped], &text[clamped..]);
    let mut start = ident_start_before(before, false);
    let mut end = clamped + after.find(|c: char| !is_ident_char(c)).unwrap_or(after.len());
    if start == end && start > 0 && before.chars().last().is_some_and(is_ident_char) {
        start = ident_start_before(before, false);
        end = clamped;
    }
    if start == end { return None; }
    let qualifier = text[..start].strip_suffix('.').and_then(|head| {
        let qual = head[ident_start_before(head, true)..].trim_matches('.');
        (!qual.is_empty()).then(|| qual.to_string())
    });
    Some((qualifier, &text[start..end], start, end))
}

fn complete_from_catalog(catalog: &CatalogIndex, qualifier: Option<&str>, prefix: &str) -> Vec<Value> {
    let pref_low = prefix.to_ascii_lowercase();
    let (mut items, mut seen) = (Vec::new(), BTreeSet::<(u64, String)>::new());
    let push = |items: &mut Vec<Value>, seen: &mut BTreeSet<(u64, String)>, label: &str, kind: u64, detail: &str| {
        if items.len() >= MAX_COMPLETIONS { return; }
        let low = label.to_ascii_lowercase();
        if (!pref_low.is_empty() && !low.starts_with(&pref_low)) || !seen.insert((kind, low)) { return; }
        items.push(json!({"label": label, "kind": kind, "detail": detail}));
    };
    if let Some(qual) = qualifier {
        for rel in catalog.relations.iter().filter(|r| rel_matches(r, qual)) {
            for col in &rel.columns {
                push(&mut items, &mut seen, &col.name, KIND_FIELD, &format!("{}.{} : {}", rel.schema, rel.name, col.data_type));
            }
        }
        for rel in catalog.relations.iter().filter(|r| r.schema.eq_ignore_ascii_case(qual)) {
            push(&mut items, &mut seen, &rel.name, rel.lsp_kind(), &format!("{} {}.{}", rel.kind_label(), rel.schema, rel.name));
        }
        for f in catalog.functions.iter().filter(|f| f.schema.eq_ignore_ascii_case(qual)) {
            push(&mut items, &mut seen, &f.name, KIND_FUNCTION, &format!("({}) -> {}", f.args, f.returns));
        }
        return items;
    }
    for rel in catalog.relations.iter().filter(|r| !r.is_system()) {
        push(&mut items, &mut seen, &rel.name, rel.lsp_kind(), &format!("{} {}.{}", rel.kind_label(), rel.schema, rel.name));
    }
    for rel in catalog.relations.iter().filter(|r| !r.is_system()) {
        for col in &rel.columns {
            push(&mut items, &mut seen, &col.name, KIND_FIELD, &format!("{}.{} : {}", rel.name, col.name, col.data_type));
        }
    }
    for s in catalog.schemas.iter().filter(|s| !is_system_schema(s)) { push(&mut items, &mut seen, s, KIND_MODULE, "schema"); }
    for kw in &catalog.keywords { push(&mut items, &mut seen, kw, KIND_KEYWORD, "SQL keyword"); }
    for s in catalog.schemas.iter().filter(|s| is_system_schema(s)) { push(&mut items, &mut seen, s, KIND_MODULE, "system schema"); }
    for f in catalog.functions.iter().filter(|f| !f.is_system()).chain(catalog.functions.iter().filter(|f| f.is_system())) {
        push(&mut items, &mut seen, &f.name, KIND_FUNCTION, &format!("({}) -> {}", f.args, f.returns));
    }
    items
}

fn rel_matches(r: &RelationEntry, qual: &str) -> bool {
    r.name.eq_ignore_ascii_case(qual) || format!("{}.{}", r.schema, r.name).eq_ignore_ascii_case(qual)
}

fn hover_markdown(catalog: &CatalogIndex, qualifier: Option<&str>, word: &str) -> Option<String> {
    if let Some(qual) = qualifier {
        for rel in catalog.relations.iter().filter(|r| rel_matches(r, qual)) {
            if let Some(col) = rel.columns.iter().find(|c| c.name.eq_ignore_ascii_case(word)) {
                return Some(format_column_hover(rel, col));
            }
        }
        if let Some(rel) = catalog.relations.iter().find(|r| r.schema.eq_ignore_ascii_case(qual) && r.name.eq_ignore_ascii_case(word)) {
            return Some(format_relation_hover(rel));
        }
        let funcs: Vec<&FunctionEntry> = catalog.functions.iter()
            .filter(|f| f.schema.eq_ignore_ascii_case(qual) && f.name.eq_ignore_ascii_case(word)).collect();
        return (!funcs.is_empty()).then(|| format_functions_hover(&funcs));
    }
    if let Some(rel) = catalog.relations.iter().find(|r| !r.is_system() && r.name.eq_ignore_ascii_case(word))
        .or_else(|| catalog.relations.iter().find(|r| r.name.eq_ignore_ascii_case(word)))
    {
        return Some(format_relation_hover(rel));
    }
    let user_funcs: Vec<&FunctionEntry> = catalog.functions.iter().filter(|f| !f.is_system() && f.name.eq_ignore_ascii_case(word)).collect();
    if !user_funcs.is_empty() { return Some(format_functions_hover(&user_funcs)); }
    let sys_funcs: Vec<&FunctionEntry> = catalog.functions.iter().filter(|f| f.name.eq_ignore_ascii_case(word)).collect();
    if !sys_funcs.is_empty() { return Some(format_functions_hover(&sys_funcs)); }
    catalog.relations.iter().filter(|r| !r.is_system()).find_map(|rel| {
        rel.columns.iter().find(|c| c.name.eq_ignore_ascii_case(word)).map(|col| format_column_hover(rel, col))
    })
}

fn sql_code_fence(body: &str) -> String {
    let (mut max_run, mut cur) = (0usize, 0usize);
    for ch in body.chars() {
        if ch == '`' { cur += 1; max_run = max_run.max(cur); } else { cur = 0; }
    }
    let fence = "`".repeat(max_run.max(2) + 1);
    format!("{fence}sql\n{body}\n{fence}")
}

fn format_column_hover(rel: &RelationEntry, col: &ColumnEntry) -> String {
    let nn = if col.not_null { " NOT NULL" } else { "" };
    sql_code_fence(&format!("{}.{}.{}: {}{nn}", rel.schema, rel.name, col.name, col.data_type))
}

fn format_relation_hover(rel: &RelationEntry) -> String {
    if rel.columns.is_empty() { return sql_code_fence(&format!("{} {}.{}", rel.kind_label(), rel.schema, rel.name)); }
    let mut lines = vec![format!("{} {}.{}(", rel.kind_label(), rel.schema, rel.name)];
    for (idx, col) in rel.columns.iter().enumerate() {
        let nn = if col.not_null { " NOT NULL" } else { "" };
        let comma = if idx + 1 < rel.columns.len() { "," } else { "" };
        lines.push(format!("  {} {}{nn}{comma}", col.name, col.data_type));
    }
    lines.push(")".to_string());
    sql_code_fence(&lines.join("\n"))
}

fn format_functions_hover(funcs: &[&FunctionEntry]) -> String {
    let lines: Vec<String> = funcs.iter().take(8).map(|f| {
        if f.returns.is_empty() { format!("{} {}.{}({})", f.kind, f.schema, f.name, f.args) }
        else { format!("{} {}.{}({}) -> {}", f.kind, f.schema, f.name, f.args, f.returns) }
    }).collect();
    sql_code_fence(&lines.join("\n"))
}

fn should_report_offline(err: &PgError) -> bool {
    let code = err.sqlstate;
    // Offline mode uses an empty in-memory catalog: only emit syntax/lexical errors (426xx).
    matches!(code, SqlState::SYNTAX_ERROR | SqlState::INVALID_NAME | SqlState::NAME_TOO_LONG)
        || code.0.starts_with(b"426")
}

/// Validate all SQL statements in `text` via `Session::parse` and return LSP diagnostics.
pub fn diagnose_document(session: &mut Session, live_db: bool, text: &str) -> Vec<Value> {
    let mut diagnostics = Vec::new();
    for (base_offset, stmt) in split_statements(text) {
        let res = session.parse("", stmt, &[]);
        let _ = session.close_statement("");
        let _ = session.sync();
        if let Err(err) = res {
            if !live_db && !should_report_offline(&err) { continue; }
            let start = err.position.map_or(base_offset, |pos| base_offset.saturating_add(pg_char_pos_to_byte(stmt, pos))).min(text.len());
            let mut message = err.message.clone();
            if let Some(hint) = err.hint.as_deref() { message.push_str(&format!("\nHint: {hint}")); }
            diagnostics.push(json!({
                "range": byte_range_to_lsp(text, start, token_end(text, start)),
                "severity": 1,
                "code": err.sqlstate.code(),
                "source": "pgarbor",
                "message": message
            }));
        }
    }
    diagnostics
}

fn token_end(text: &str, start: usize) -> usize {
    let Some(mut chars) = text.get(start..).map(str::chars) else { return text.len() };
    let Some(first) = chars.next() else { return start };
    if is_ident_char(first) {
        start + first.len_utf8() + chars.take_while(|c| is_ident_char(*c)).map(char::len_utf8).sum::<usize>()
    } else if matches!(first, '\n' | '\r') {
        start
    } else {
        start + first.len_utf8()
    }
}

/// Split SQL text into `(byte_start, trimmed_stmt)` slices respecting quotes, comments, and `$tag$`.
pub fn split_statements(text: &str) -> Vec<(usize, &str)> {
    let bytes = text.as_bytes();
    let (mut out, mut start, mut i) = (Vec::new(), 0usize, 0usize);
    let (mut in_single, mut esc_single, mut in_double, mut in_line_comment, mut block_depth) = (false, false, false, false, 0u32);
    let mut dollar_tag: Option<&str> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' { in_line_comment = false; }
            i += 1;
        } else if block_depth > 0 {
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') { block_depth += 1; i += 2; }
            else if b == b'*' && bytes.get(i + 1) == Some(&b'/') { block_depth -= 1; i += 2; }
            else { i += 1; }
        } else if let Some(tag) = dollar_tag {
            if bytes[i..].starts_with(tag.as_bytes()) { i += tag.len(); dollar_tag = None; } else { i += 1; }
        } else if in_single {
            if esc_single && b == b'\\' { i = (i + 2).min(bytes.len()); }
            else if b == b'\'' && bytes.get(i + 1) == Some(&b'\'') { i += 2; }
            else { if b == b'\'' { in_single = false; esc_single = false; } i += 1; }
        } else if in_double {
            if b == b'"' && bytes.get(i + 1) == Some(&b'"') { i += 2; }
            else { if b == b'"' { in_double = false; } i += 1; }
        } else {
            match b {
                b'E' | b'e' if bytes.get(i + 1) == Some(&b'\'')
                    && !i.checked_sub(1).and_then(|p| bytes.get(p)).is_some_and(|p| p.is_ascii_alphanumeric() || *p == b'_' || *p == b'$') =>
                { in_single = true; esc_single = true; i += 2; }
                b'\'' => { in_single = true; esc_single = false; i += 1; }
                b'"' => { in_double = true; i += 1; }
                b'-' if bytes.get(i + 1) == Some(&b'-') => { in_line_comment = true; i += 2; }
                b'/' if bytes.get(i + 1) == Some(&b'*') => { block_depth = 1; i += 2; }
                b'$' => if let Some(tag) = match_dollar_tag(&text[i..]) { dollar_tag = Some(tag); i += tag.len(); } else { i += 1; },
                b';' => { push_statement(text, start, i, &mut out); i += 1; start = i; }
                _ => { i += 1; }
            }
        }
    }
    push_statement(text, start, bytes.len(), &mut out);
    out
}

fn match_dollar_tag(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'$') { return None; }
    for (j, &c) in bytes.iter().enumerate().skip(1) {
        if c == b'$' { return s.get(..=j); }
        let ok = if j == 1 { c.is_ascii_alphabetic() || c == b'_' } else { c.is_ascii_alphanumeric() || c == b'_' };
        if !ok { return None; }
    }
    None
}

fn push_statement<'a>(text: &'a str, start: usize, end: usize, out: &mut Vec<(usize, &'a str)>) {
    let Some(raw) = text.get(start..end) else { return };
    let leading = raw.len() - raw.trim_start().len();
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !is_only_comments(trimmed) { out.push((start + leading, trimmed)); }
}

fn is_only_comments(s: &str) -> bool {
    let (bytes, mut i) = (s.as_bytes(), 0usize);
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() { i += 1; }
        else if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1u32;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') { depth += 1; i += 2; }
                else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') { depth -= 1; i += 2; }
                else { i += 1; }
            }
        } else {
            return false;
        }
    }
    true
}

fn apply_content_changes(initial: &str, changes: &[Value]) -> String {
    let mut text = initial.to_string();
    for change in changes {
        let Some(new_text) = change.get("text").and_then(Value::as_str) else { continue };
        if let Some(range) = change.get("range") {
            let coord = |end: &str, k: &str| range.get(end).and_then(|p| p.get(k)).and_then(Value::as_u64).unwrap_or(0).min(u32::MAX as u64) as u32;
            let start = position_to_offset(&text, coord("start", "line"), coord("start", "character"));
            let end = position_to_offset(&text, coord("end", "line"), coord("end", "character")).max(start);
            text.replace_range(start..end, new_text);
        } else {
            text = new_text.to_string();
        }
    }
    text
}

fn pg_char_pos_to_byte(text: &str, pos_1based: u32) -> usize {
    text.char_indices().nth(pos_1based.saturating_sub(1) as usize).map_or(text.len(), |(idx, _)| idx)
}

fn offset_to_position(text: &str, byte_offset: usize) -> (u32, u32) {
    let (clamped, mut line, mut col) = (byte_offset.min(text.len()), 0u32, 0u32);
    for (idx, ch) in text.char_indices() {
        if idx >= clamped { break; }
        if ch == '\n' { line += 1; col = 0; } else { col += ch.len_utf16() as u32; }
    }
    (line, col)
}

fn position_to_offset(text: &str, target_line: u32, target_col: u32) -> usize {
    let (mut line, mut col) = (0u32, 0u32);
    for (idx, ch) in text.char_indices() {
        if line == target_line && col >= target_col { return idx; }
        if ch == '\n' { if line == target_line { return idx; } line += 1; col = 0; }
        else { col += ch.len_utf16() as u32; }
    }
    text.len()
}

fn byte_range_to_lsp(text: &str, start: usize, end: usize) -> Value {
    let (s_line, s_col) = offset_to_position(text, start);
    let (e_line, e_col) = offset_to_position(text, end.max(start));
    json!({"start": {"line": s_line, "character": s_col}, "end": {"line": e_line, "character": e_col}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(v: &Value) -> Vec<u8> { let mut out = Vec::new(); write_message(&mut out, v).expect("frame message"); out }
    fn read_all(bytes: &[u8]) -> Vec<Value> {
        let (mut cursor, mut msgs) = (Cursor::new(bytes), Vec::new());
        while let Some(raw) = read_message(&mut cursor).expect("read framed") { msgs.push(serde_json::from_str(&raw).expect("valid json")); }
        msgs
    }
    fn send(server: &mut LspServer<'_>, payload: Value) -> Vec<Value> { server.handle_raw(&serde_json::to_string(&payload).expect("json")) }

    #[test]
    fn content_length_framing_roundtrip_and_errors() {
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "shutdown"});
        let mut buf = frame(&req);
        buf.extend_from_slice(b"content-length: 2\r\nX-Extra: ok\r\n\r\n{}");
        let mut cursor = Cursor::new(&buf);
        assert_eq!(read_message(&mut cursor).expect("m1").as_deref(), Some(serde_json::to_string(&req).expect("s").as_str()));
        assert_eq!(read_message(&mut cursor).expect("m2").as_deref(), Some("{}"));
        assert_eq!(read_message(&mut cursor).expect("eof"), None);
        assert!(read_message(&mut Cursor::new(b"X-Header: 1\r\n\r\n")).is_err());
    }

    #[test]
    fn initialize_shutdown_exit_lifecycle() {
        let db = Database::in_memory().expect("in-memory db");
        let mut session = db.session("main", SessionOptions::default()).expect("session");
        let mut input = Vec::new();
        for msg in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown"}),
            json!({"jsonrpc": "2.0", "method": "exit"}),
        ] {
            input.extend(frame(&msg));
        }
        let mut out = Vec::new();
        assert_eq!(serve_io(&mut session, false, Cursor::new(input), &mut out).expect("serve"), 0);
        let msgs = read_all(&out);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["result"]["capabilities"]["hoverProvider"], true);
        assert_eq!(msgs[0]["result"]["serverInfo"]["name"], "pgarbor-lsp");
        assert_eq!(msgs[1]["result"], Value::Null);
        session.close();
        let _ = db.close();
    }

    #[test]
    fn offline_syntax_diagnostics_and_keyword_completion() {
        let db = Database::in_memory().expect("in-memory db");
        let mut session = db.session("main", SessionOptions::default()).expect("session");
        let mut server = LspServer::new(&mut session, false);
        let open_res = send(&mut server, json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": "file:///q.sql", "text": "SELECT 1;\nSELEC 2;"}}}));
        let diags = open_res[0]["params"]["diagnostics"].as_array().expect("diags");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0]["code"], "42601");
        assert_eq!(diags[0]["range"]["start"]["line"], 1);
        assert_eq!(diags[0]["range"]["start"]["character"], 0);
        let missing_res = send(&mut server, json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": "file:///q.sql"}, "contentChanges": [{"text": "SELECT id FROM nonexistent_tbl;"}]}}));
        assert_eq!(missing_res[0]["params"]["diagnostics"].as_array().expect("diags").len(), 0);
        let comp = send(&mut server, json!({"jsonrpc": "2.0", "id": 7, "method": "textDocument/completion", "params": {"textDocument": {"uri": "file:///q.sql"}, "position": {"line": 0, "character": 3}}}));
        assert!(comp[0]["result"]["items"].as_array().expect("items").iter().any(|it| it["label"] == "SELECT"));
        session.close();
        let _ = db.close();
    }

    #[test]
    fn live_catalog_diagnostics_completions_and_hover() {
        let db = Database::in_memory().expect("in-memory db");
        let mut setup = db.session("main", SessionOptions::default()).expect("setup");
        setup.simple_query("CREATE TABLE users (id integer NOT NULL, email text); CREATE FUNCTION greet(name text) RETURNS text LANGUAGE sql AS $$ SELECT 'hi ' || name $$;").expect("ddl");
        setup.close();
        let mut session = db.session("main", SessionOptions::default()).expect("session");
        let mut server = LspServer::new(&mut session, true);
        let open = send(&mut server, json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": "file:///live.sql", "text": "SELECT users.missing_col FROM users;"}}}));
        let diags = open[0]["params"]["diagnostics"].as_array().expect("diags");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0]["code"], "42703");
        let _ = send(&mut server, json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": "file:///live.sql"}, "contentChanges": [{"text": "SELECT users. FROM users"}]}}));
        let comp = send(&mut server, json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/completion", "params": {"textDocument": {"uri": "file:///live.sql"}, "position": {"line": 0, "character": 13}}}));
        let items = comp[0]["result"]["items"].as_array().expect("items");
        assert!(items.iter().any(|it| it["label"] == "email") && items.iter().any(|it| it["label"] == "id"));
        let hover_tbl = send(&mut server, json!({"jsonrpc": "2.0", "id": 3, "method": "textDocument/hover", "params": {"textDocument": {"uri": "file:///live.sql"}, "position": {"line": 0, "character": 22}}}));
        let md = hover_tbl[0]["result"]["contents"]["value"].as_str().expect("table hover");
        assert!(md.contains("TABLE public.users") && md.contains("email text"));
        let _ = send(&mut server, json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": "file:///live.sql"}, "contentChanges": [{"text": "SELECT greet('world');"}]}}));
        let hover_fn = send(&mut server, json!({"jsonrpc": "2.0", "id": 4, "method": "textDocument/hover", "params": {"textDocument": {"uri": "file:///live.sql"}, "position": {"line": 0, "character": 9}}}));
        let fmd = hover_fn[0]["result"]["contents"]["value"].as_str().expect("fn hover");
        assert!(fmd.contains("public.greet") && fmd.contains("text"));
        let close = send(&mut server, json!({"jsonrpc": "2.0", "method": "textDocument/didClose", "params": {"textDocument": {"uri": "file:///live.sql"}}}));
        assert_eq!(close[0]["params"]["diagnostics"].as_array().expect("empty").len(), 0);
        session.close();
        let _ = db.close();
    }

    #[test]
    fn hardening_utf8_dollar_escape_headers_bounds_and_backticks() {
        assert_eq!(split_statements("SELECT $$héllo; world$$; SELECT E'it\\';still';").len(), 2);
        let long_hdr = format!("X-Pad: {}\r\nContent-Length: 2\r\n\r\n{{}}", "a".repeat(MAX_HEADER_LINE_BYTES + 1));
        assert!(read_message(&mut Cursor::new(long_hdr.as_bytes())).is_err());
        let many_hdrs = format!("{}Content-Length: 2\r\n\r\n{{}}", "X-H: 1\r\n".repeat(MAX_HEADERS + 1));
        assert!(read_message(&mut Cursor::new(many_hdrs.as_bytes())).is_err());
        let rel = RelationEntry { schema: "s```x".into(), name: "t".into(), kind: "r".into(), columns: vec![] };
        assert!(format_relation_hover(&rel).starts_with("````sql\n"));
        assert_eq!(apply_content_changes("ab", &[json!({"range": {"start": {"line": 0, "character": 1u64 << 40}, "end": {"line": 0, "character": 1u64 << 40}}, "text": "c"})]), "abc");
        let db = Database::in_memory().expect("in-memory db");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        let mut srv = LspServer::new(&mut s, false);
        for i in 0..(MAX_DOCUMENTS + 5) { srv.store_doc(&format!("file:///{i}.sql"), String::new()); }
        assert_eq!(srv.documents.len(), MAX_DOCUMENTS);
        s.close();
        let _ = db.close();
    }
}
