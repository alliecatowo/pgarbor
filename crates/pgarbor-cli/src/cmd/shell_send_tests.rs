use std::io::Write;
use std::sync::{Arc, Mutex};

use super::{parse_g_options, run_sent};
use crate::cmd::shell_meta::ShellSettings;
use crate::ctx::Ctx;
use crate::display::Display;
use crate::sql_script::{ItemKind, ScriptItem};
use crate::table::{Format, Separator};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn text(buf: &Buf) -> String {
    String::from_utf8_lossy(&buf.0.lock().expect("lock")).into_owned()
}

fn sent_item(sql: &str, command: &str) -> ScriptItem {
    ScriptItem { kind: ItemKind::Sent { command: command.to_string() }, text: sql.to_string(), line: 1, index: 1 }
}

#[test]
fn parses_g_options_and_targets() {
    let parsed = parse_g_options("(format=unaligned tuples_only=on)").expect("parse");
    assert_eq!(parsed.options, vec![("format".into(), Some("unaligned".into())), ("tuples_only".into(), Some("on".into()))]);
    assert_eq!(parsed.rest, "");

    let parsed = parse_g_options("(fieldsep='|') out.txt").expect("parse");
    assert_eq!(parsed.options, vec![("fieldsep".into(), Some("|".into()))]);
    assert_eq!(parsed.rest, "out.txt");

    let parsed = parse_g_options("(fieldsep=\"a b\" title='it''s' tuples_only) | cat").expect("parse");
    assert_eq!(
        parsed.options,
        vec![
            ("fieldsep".into(), Some("a b".into())),
            ("title".into(), Some("it's".into())),
            ("tuples_only".into(), None),
        ]
    );
    assert_eq!(parsed.rest, "| cat");

    assert!(parse_g_options("(format=csv").is_err());
    assert!(parse_g_options("(fieldsep='|)").is_err());
    assert!(parse_g_options("(=csv)").is_err());
}

#[test]
fn g_options_apply_and_restore_display_on_success_and_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = pgarbor::Database::create(dir.path().join("gsend.pga"), pgarbor::OpenOptions::default()).expect("db");
    let mut session = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    let mut settings = ShellSettings { display: Display::plain(), ..ShellSettings::default() };
    settings.display.style.format = Format::Aligned;
    settings.display.style.field_sep = Separator { text: ",".into(), zero: false };
    let saved = settings.display.clone();

    // Success: unaligned + tuples_only=on.
    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    let cmd = "\\g (format=unaligned tuples_only=on)";
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("SELECT 1 AS a, 2 AS b", cmd), cmd).expect("run");
    assert!(!ctx.failed, "stderr: {}", text(&err));
    assert_eq!(text(&out), "1,2\n");
    assert_eq!(settings.display, saved);

    // Success: fieldsep='|' with unaligned output.
    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    let cmd = "\\g (format=unaligned fieldsep='|' tuples_only=on)";
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("SELECT 1 AS a, 2 AS b", cmd), cmd).expect("run");
    assert!(!ctx.failed, "stderr: {}", text(&err));
    assert_eq!(text(&out), "1|2\n");
    assert_eq!(settings.display, saved);

    // Error during query restores display.
    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    let cmd = "\\g (format=csv tuples_only=on)";
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("SELECT 1/0", cmd), cmd).expect("run");
    assert!(ctx.failed);
    assert_eq!(settings.display, saved);

    // Invalid option reports diagnostic and restores display without running the query.
    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    let cmd = "\\g (format=csv bogus=1)";
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("SELECT 1", cmd), cmd).expect("run");
    assert!(ctx.failed);
    assert_eq!(text(&out), "");
    assert!(text(&err).contains("unknown option: bogus"), "stderr: {}", text(&err));
    assert_eq!(settings.display, saved);

    // Syntax error in options reports diagnostic and restores display.
    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    let cmd = "\\g (format=csv";
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("SELECT 1", cmd), cmd).expect("run");
    assert!(ctx.failed);
    assert_eq!(text(&out), "");
    assert!(text(&err).contains("missing closing ')'"), "stderr: {}", text(&err));
    assert_eq!(settings.display, saved);

    // File target with options.
    let out_file = dir.path().join("result.csv");
    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    let cmd = format!("\\g (format=csv) {}", out_file.display());
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("SELECT 1 AS a, 2 AS b", &cmd), &cmd).expect("run");
    assert!(!ctx.failed, "stderr: {}", text(&err));
    assert_eq!(std::fs::read_to_string(&out_file).expect("read"), "a,b\n1,2\n");
    assert_eq!(settings.display, saved);

    // \crosstabview pivots 3-column results and reports PG 18.7 diagnostics on invalid ones.
    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("VALUES ('r1','c1',1),('r2','c2',2)", "\\crosstabview"), "\\crosstabview").expect("crosstabview ok");
    assert!(!ctx.failed, "stderr: {}", text(&err));
    assert!(text(&out).contains("c1") && text(&out).contains("c2"), "stdout: {}", text(&out));

    let (out, err) = (Buf::default(), Buf::default());
    let mut ctx = Ctx::with_sinks(false, Box::new(out.clone()), Box::new(err.clone()));
    run_sent(&mut ctx, &mut session, &mut settings, "main", &sent_item("SELECT 1", "\\crosstabview"), "\\crosstabview").expect("crosstabview diag");
    assert!(ctx.failed);
    assert!(text(&err).contains("\\crosstabview: query must return at least three columns"), "stderr: {}", text(&err));

    session.close();
    db.close().expect("close");
}
