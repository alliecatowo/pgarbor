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
