use std::io::Cursor;

use pgarbor::{Database, SessionOptions, StatementResult};

use super::*;
use crate::ctx::Ctx;

#[test]
fn send_command_after_copy_from_stdin_replays_after_data() {
    let items = split_script("COPY ct FROM stdin; SELECT 99 \\g\n30\n\\.\n").expect("valid script");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0].kind, ItemKind::CopyFromStdin { data: b"30\n".to_vec() });
    assert_eq!(items[0].text, "COPY ct FROM stdin");
    assert_eq!(items[0].line, 1);
    assert_eq!(items[1].kind, ItemKind::Sent { command: "\\g".into() });
    assert_eq!(items[1].text, "SELECT 99 ");
    assert_eq!(items[1].line, 1);
}

#[test]
fn send_command_after_copy_preserves_preceding_statements_and_bare_g() {
    let items = split_script("COPY ct FROM stdin; SELECT 1; SELECT 99 \\gx\n30\n\\.\n").expect("valid");
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0].kind, ItemKind::CopyFromStdin { data: b"30\n".to_vec() });
    assert_eq!(items[1].kind, ItemKind::Statement);
    assert_eq!(items[1].text, "SELECT 1");
    assert_eq!(items[2].kind, ItemKind::Sent { command: "\\gx".into() });
    assert_eq!(items[2].text, "SELECT 99 ");

    let bare = split_script("COPY ct FROM stdin; \\g\n40\n\\.\n").expect("valid");
    assert_eq!(bare.len(), 2, "{bare:?}");
    assert_eq!(bare[0].kind, ItemKind::CopyFromStdin { data: b"40\n".to_vec() });
    assert_eq!(bare[1].kind, ItemKind::Sent { command: "\\g".into() });
    assert_eq!(bare[1].text, "");
}

#[test]
fn two_copy_headers_with_trailing_send_command_replay_in_order() {
    let items = split_script("COPY a FROM stdin; COPY b FROM stdin; SELECT 99 \\g\n1\n\\.\n2\n\\.\n").expect("valid");
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0].kind, ItemKind::CopyFromStdin { data: b"1\n".to_vec() });
    assert_eq!(items[1].kind, ItemKind::CopyFromStdin { data: b"2\n".to_vec() });
    assert_eq!(items[2].kind, ItemKind::Sent { command: "\\g".into() });
    assert_eq!(items[2].text, "SELECT 99 ");
}

#[test]
fn single_line_splitter_emits_on_newline_and_respects_quotes_and_copy() {
    let mut splitter = ScriptSplitter::new();
    splitter.set_single_line(true);

    let first = splitter.push_line("SELECT 1 -- note\n").expect("line 1");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].kind, ItemKind::Statement);
    assert_eq!(first[0].text, "SELECT 1 -- note");

    assert!(splitter.push_line("-- comment only\n").expect("comment").is_empty());
    assert!(splitter.push_line("SELECT 'hello\n").expect("open quote").is_empty());
    let closed = splitter.push_line("world'\n").expect("close quote");
    assert_eq!(closed.len(), 1);
    assert_eq!(query_text(&closed[0].text), "SELECT 'hello\nworld';");

    assert!(splitter.push_line("COPY t FROM stdin\n").expect("copy header").is_empty());
    assert_eq!(splitter.state(), SplitState::InCopyData);
    assert!(splitter.push_line("10\n").expect("copy row").is_empty());
    let copied = splitter.push_line("\\.\n").expect("copy end");
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].kind, ItemKind::CopyFromStdin { data: b"10\n".to_vec() });
    assert_eq!(copied[0].text, "COPY t FROM stdin");
}

#[test]
fn meta_copy_from_stdin_loads_rows_until_terminator_or_eof() {
    let db = Database::in_memory().expect("db");
    let mut session = db.connect(None, SessionOptions::default()).expect("session");
    session.simple_query_raw("CREATE TABLE ct (id int, label text)");

    let err1 = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    struct SharedErr(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedErr {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut ctx = Ctx::with_sinks(false, Box::new(Vec::new()), Box::new(SharedErr(err1.clone())));
    let payload = Cursor::new(b"1\talpha\n2\tbeta\n\\.\r\nignored\n".to_vec());
    crate::copy_io::meta_copy_with_stdin(&mut ctx, &mut session, "ct FROM stdin", payload).expect("copy with terminator");
    let e1 = String::from_utf8_lossy(&err1.lock().unwrap_or_else(std::sync::PoisonError::into_inner)).into_owned();
    assert!(e1.is_empty(), "payload stderr: {e1}");

    let eof_payload = Cursor::new(b"3\tgamma\n".to_vec());
    crate::copy_io::meta_copy_with_stdin(&mut ctx, &mut session, "ct FROM stdin", eof_payload).expect("copy to eof");
    let e2 = String::from_utf8_lossy(&err1.lock().unwrap_or_else(std::sync::PoisonError::into_inner)).into_owned();
    assert!(e2.is_empty(), "eof stderr: {e2}");

    let out = session.simple_query_raw("SELECT id, label FROM ct ORDER BY id");
    assert!(out.error.is_none(), "{:?}", out.error);
    let StatementResult::Rows { rows, .. } = &out.statements[0].result else {
        panic!("expected rows");
    };
    assert_eq!(rows.len(), 3);
}
