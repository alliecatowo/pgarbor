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

#[test]
fn the_query_keeps_the_blanks_before_its_semicolon() {
    // psql sends "select 1 + ;" as typed, so an error's LINE shows the space before the `;`.
    let items = split_script("select 1 + ;\n").unwrap();
    assert_eq!(query_text(&items[0].text), "select 1 + ;");
    let items = split_script("select 1 +\n;\n").unwrap();
    assert_eq!(query_text(&items[0].text), "select 1 +\n;");
}

#[test]
fn splits_boundaries_and_quoted_semicolons() {
    let items = split_script("select ';'; select 2 -- ;\n; select $$;$$; select (1; 2);").expect("valid script");
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].text, "select ';'");
    // The blank line before the `;` is part of the query psql sends.
    assert_eq!(items[1].text, "select 2 -- ;\n");
    assert_eq!(items[2].text, "select $$;$$");
    assert_eq!(items[3].text, "select (1; 2)");
}

#[test]
fn handles_meta_trailing_and_nested_comments() {
    let items = split_script("\\echo hi\n/* outer /* nested */ end */ select 1").expect("valid script");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].kind, ItemKind::Meta);
    assert_eq!(items[1].text, "/* outer /* nested */ end */ select 1");
}

/// The shape of a PostgreSQL 18 `pg_dump` file: comments, then `\restrict`, and after the
/// last statement comments and `\unrestrict`.
#[test]
fn a_backslash_command_after_comments_is_a_command() {
    let items = split_script("--\n-- dump\n--\n\n\\restrict k1\n\n/* a */\nselect 1;\n\n--\n-- done\n--\n\n\\unrestrict k1\n\n")
        .expect("valid script");
    let texts: Vec<_> = items.iter().map(|i| (i.kind.clone(), i.text.as_str())).collect();
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert_eq!(texts[0], (ItemKind::Meta, "\\restrict k1"));
    assert!(matches!(texts[1].0, ItemKind::Statement) && texts[1].1.ends_with("select 1"));
    assert_eq!(texts[2], (ItemKind::Meta, "\\unrestrict k1"));
    // Inside a comment or a string a backslash is text.
    let items = split_script("/* a\n\\restrict k\n*/ select '\n\\echo';").expect("valid script");
    assert_eq!(items.len(), 1);
}

#[test]
fn a_backslash_semicolon_separates_statements_without_its_backslash() {
    let items = split_script("select 1 as a \\; select 2 as b;\n").expect("valid script");
    let texts: Vec<_> = items.iter().map(|i| i.text.as_str()).collect();
    // psql keeps the blank before the `\;` as it keeps one before a `;` (its error LINE shows
    // "select 1 + ;" for "select 1 + \;").
    assert_eq!(texts, ["select 1 as a ", "select 2 as b"], "{items:?}");
}

#[test]
fn a_send_command_ends_the_statement_it_follows() {
    let items = split_script("select 1 as a \\gset p_\nselect 2 \\g | cat\nselect 3 \\gx\n").expect("valid script");
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0].text, "select 1 as a ");
    assert_eq!(items[0].kind, ItemKind::Sent { command: "\\gset p_".into() });
    assert_eq!(items[1].kind, ItemKind::Sent { command: "\\g | cat".into() });
    assert_eq!(items[2].kind, ItemKind::Sent { command: "\\gx".into() });
    assert_eq!(sent_query_text(&items[0].text), "select 1 as a ");
}

#[test]
fn a_send_command_inside_a_string_or_comment_is_text() {
    let items = split_script("select 'a\\g';\nselect 2 -- \\g\n;\n").expect("valid script");
    assert_eq!(items.len(), 2, "{items:?}");
    assert!(items.iter().all(|i| i.kind == ItemKind::Statement));
}

#[test]
fn a_send_command_on_its_own_line_with_nothing_pending_has_empty_text() {
    let items = split_script("select 1;\n\\g\n").expect("valid script");
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[1].kind, ItemKind::Sent { command: "\\g".into() });
    assert_eq!(items[1].text, "");
}

/// Texts from psql 18.6.
#[test]
fn restricted_mode_refuses_other_commands_until_the_key_comes() {
    let mut mode = RestrictedMode::default();
    assert_eq!(mode.command("\\echo hi"), Ok(false));
    assert_eq!(mode.command("\\restrict"), Err("\\restrict: missing required argument".to_owned()));
    assert_eq!(mode.command("\\unrestrict a"), Err("\\unrestrict: not currently in restricted mode".to_owned()));
    assert_eq!(mode.command("\\restrict k1"), Ok(true));
    let refused = Err("backslash commands are restricted; only \\unrestrict is allowed".to_owned());
    assert_eq!(mode.command("\\echo hi"), refused);
    assert_eq!(mode.command("\\restrict k2"), refused);
    assert_eq!(mode.command("\\unrestrict"), Err("\\unrestrict: missing required argument".to_owned()));
    assert_eq!(mode.command("\\unrestrict zz"), Err("\\unrestrict: wrong key".to_owned()));
    assert_eq!(mode.command("\\unrestrict k1"), Ok(true));
    assert_eq!(mode.command("\\echo hi"), Ok(false));
}

#[test]
fn copy_block_collects_raw_lines() {
    let items = split_script("COPY t FROM stdin;\na\tb\n\\.\n").expect("valid COPY");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text, "COPY t FROM stdin");
    assert_eq!(items[0].kind, ItemKind::CopyFromStdin { data: b"a\tb\n".to_vec() });
}

#[test]
fn statements_after_copy_from_stdin_on_same_line_run_after_the_data() {
    let items = split_script("COPY t FROM stdin; select 1; select 2;\n1\n\\.\nselect 3;\n").expect("valid COPY");
    let kinds: Vec<_> = items.iter().map(|i| (i.kind.clone(), i.text.as_str(), i.line, i.index)).collect();
    assert_eq!(kinds, vec![
        (ItemKind::CopyFromStdin { data: b"1\n".to_vec() }, "COPY t FROM stdin", 1, 1),
        (ItemKind::Statement, "select 1", 1, 2),
        (ItemKind::Statement, "select 2", 1, 3),
        (ItemKind::Statement, "select 3", 4, 4),
    ]);
}

#[test]
fn comment_only_copy_tail_does_not_block_following_meta() {
    let items = split_script("COPY t FROM stdin; -- load\n1\n\\.\n\\echo done\n").expect("valid COPY");
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].kind, ItemKind::Meta);
    assert_eq!(items[1].text, "\\echo done");
}

#[test]
fn copy_tail_keeps_an_unfinished_block_comment() {
    let items = split_script("COPY t FROM stdin; /* note\n1\n\\.\ncontinued */ SELECT 2;\n").unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].text, "/* note\ncontinued */ SELECT 2");
    assert!(split_script("COPY t FROM stdin; /* note\n1\n\\.\n").is_err());
}

#[test]
fn two_copy_headers_preserve_both_payloads_and_the_last_statement() {
    let script = "COPY a FROM stdin; COPY b FROM stdin; SELECT '雪';\nα\n\\.\nβ\n\\.\n";
    let items = split_script(script).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].kind, ItemKind::CopyFromStdin { data: "α\n".as_bytes().to_vec() });
    assert_eq!(items[1].kind, ItemKind::CopyFromStdin { data: "β\n".as_bytes().to_vec() });
    assert_eq!(items[2].text, "SELECT '雪'");
}

#[test]
fn copy_tail_with_open_statement_continues_after_data() {
    let items = split_script("COPY t FROM stdin; select\n1\n\\.\n2;\n").expect("valid COPY");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].kind, ItemKind::CopyFromStdin { data: b"1\n".to_vec() });
    assert_eq!(items[1].kind, ItemKind::Statement);
    assert_eq!(items[1].text, "select\n2");
}

#[test]
fn copy_to_is_not_copy_input_even_when_stdin_appears() {
    let script = "COPY (SELECT * FROM stdin WHERE true) TO stdout;\n\
                  COPY (select 'from stdin' from t) TO STDOUT;\n\
                  COPY t TO stdout /* FROM stdin */;\n\
                  select 4;\n";
    let items = split_script(script).expect("COPY TO needs no data block");
    assert_eq!(items.len(), 4);
    assert!(items.iter().all(|i| i.kind == ItemKind::Statement));
    assert_eq!(items[0].text, "COPY (SELECT * FROM stdin WHERE true) TO stdout");
    assert_eq!(items[3].text, "select 4");
    assert_eq!(items[3].line, 4);
}

#[test]
fn multiline_copy_with_column_and_option_lists_still_reads_data() {
    let items = split_script("select 1;\nCOPY t (a, b)\nFROM STDIN WITH (FORMAT csv);\n1,2\n\\.\nselect 3;\n")
        .expect("valid COPY");
    assert_eq!(items.len(), 3);
    assert_eq!(items[1].kind, ItemKind::CopyFromStdin { data: b"1,2\n".to_vec() });
    assert_eq!(items[1].text, "COPY t (a, b)\nFROM STDIN WITH (FORMAT csv)");
    assert_eq!((items[1].line, items[1].index), (2, 2));
    assert_eq!((items[2].text.as_str(), items[2].line, items[2].index), ("select 3", 6, 3));
}

#[test]
fn unterminated_copy_data_reports_the_copy_line() {
    let err = split_script("select 1; select\n2; COPY t FROM stdin;\n1\n").expect_err("missing \\.");
    assert_eq!(err.exit, crate::exit::Exit::DATA_ERR);
    assert!(err.message.contains("unterminated COPY data block"));
    assert!(err.detail.as_deref().is_some_and(|detail| detail.contains("line 2")));
}

#[test]
fn unterminated_quote_reports_data_error() {
    let err = split_script("select 'open").expect_err("unterminated quote");
    assert_eq!(err.exit, crate::exit::Exit::DATA_ERR);
    assert!(err.message.contains("unterminated quoted string"));
}

#[test]
fn prompt_state_tracks_lexical_context() {
    let mut splitter = ScriptSplitter::new();
    splitter.push_line("select (1\n").expect("line");
    assert_eq!(splitter.state(), SplitState::InParen(1));
    splitter.push_line(" + 2)\n").expect("line");
    assert_eq!(splitter.state(), SplitState::InStatement);
}

#[test]
fn handles_escape_quotes_and_semicolons_in_nested_comments() {
    let items = split_script(r"select E'it\'s; ok'; /* outer /* ; */ still */ select 2;")
        .expect("valid escaped string and nested comment");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].text, r"select E'it\'s; ok'");
    assert!(items[1].text.contains("/* outer /* ; */ still */"));
}

#[test]
fn prompt_state_reports_quote_comment_and_dollar_tag() {
    let mut splitter = ScriptSplitter::new();
    splitter.push_line("select 'open\n").expect("line");
    assert_eq!(splitter.state(), SplitState::InSingleQuote);
    splitter.buf.clear();
    splitter.push_line("select \"open\n").expect("line");
    assert_eq!(splitter.state(), SplitState::InDoubleQuote);
    splitter.buf.clear();
    splitter.push_line("select $body$open\n").expect("line");
    assert_eq!(splitter.state(), SplitState::InDollarQuote("$body$".to_owned()));
    splitter.buf.clear();
    splitter.push_line("/* outer /* inner\n").expect("line");
    assert_eq!(splitter.state(), SplitState::InBlockComment(2));
}

#[test]
fn nonconforming_strings_treat_backslash_as_escape_inside_single_quotes() {
    let mut splitter = ScriptSplitter::new();
    splitter.set_standard_conforming_strings(false);
    let mut items = splitter.push_line("select 'it\\'s'; select 'a\\\\'; select $$it\\'s$$;\n").expect("valid");
    items.extend(splitter.finish().expect("finish"));
    let texts: Vec<_> = items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(texts, ["select 'it\\'s'", "select 'a\\\\'", "select $$it\\'s$$"]);
    splitter.set_standard_conforming_strings(true);
    assert!(splitter.push_line("select 'it\\'s';\n").expect("line").is_empty());
    assert!(splitter.finish().is_err());
}

#[test]
fn unterminated_constructs_report_the_buffer_start_line() {
    for sql in ["select 'open", "select \"open", "select $tag$open", "select /* open"] {
        let err = split_script(sql).expect_err("unterminated lexical construct");
        assert_eq!(err.exit, crate::exit::Exit::DATA_ERR);
        assert!(err.detail.as_deref().is_some_and(|detail| detail.contains("line 1")));
    }
}
