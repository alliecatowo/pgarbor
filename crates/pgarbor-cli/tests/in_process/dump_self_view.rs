//! `dump` refuses a view whose definition reads the view itself (PostgreSQL 18.6 accepts that
//! definition, and a dump cannot recreate it in one CREATE VIEW). A plain view still dumps.

use std::ffi::OsString;
use std::io::Write;
use std::sync::{Arc, Mutex};

use pgarbor_cli::ctx::Ctx;
use pgarbor_cli::exit::Exit;
use pgarbor_cli::run_with;

#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("output lock poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run(args: &[&str]) -> (Exit, String, String) {
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let (out, err) = (stdout.clone(), stderr.clone());
    let exit = run_with(args.iter().map(OsString::from), move |cli| {
        Ctx::with_sinks(cli.json, Box::new(SharedBuf(out)), Box::new(SharedBuf(err)))
    });
    let out = String::from_utf8_lossy(&stdout.lock().expect("stdout lock")).into_owned();
    let err = String::from_utf8_lossy(&stderr.lock().expect("stderr lock")).into_owned();
    (exit, out, err)
}

fn database_with(script: &str, name: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join(format!("{name}.pga")).to_string_lossy().into_owned();
    assert_eq!(run(&["pgarbor", "init", &db]).0, Exit::OK);
    let file = dir.path().join("script.sql");
    std::fs::write(&file, script).expect("write script");
    let file = file.to_string_lossy().into_owned();
    let (exit, out, err) = run(&["pgarbor", "import", &file, "--db", &db]);
    assert_eq!(exit, Exit::OK, "stdout={out}\nstderr={err}");
    (dir, db)
}

#[test]
fn dump_refuses_a_view_that_reads_itself() {
    let (_dir, db) = database_with(
        "CREATE TABLE b (x int);\nCREATE VIEW sv AS SELECT x FROM b;\nCREATE OR REPLACE VIEW sv AS SELECT x FROM sv;\n",
        "self",
    );
    let (exit, out, err) = run(&["pgarbor", "dump", &db]);
    assert_eq!(exit, Exit::UNSUPPORTED, "stdout={out}\nstderr={err}");
    assert!(err.contains("its definition reads the view itself"), "stderr={err}");
}

#[test]
fn dump_keeps_a_plain_view() {
    let (_dir, db) = database_with("CREATE TABLE b (x int);\nCREATE VIEW pv AS SELECT x FROM b;\n", "plain");
    let (exit, out, err) = run(&["pgarbor", "dump", &db]);
    assert_eq!(exit, Exit::OK, "stdout={out}\nstderr={err}");
    assert!(out.contains("CREATE VIEW"), "stdout={out}");
}

#[test]
fn dump_refreshes_only_the_views_postgresql_can_refresh() {
    // `ma` is unpopulated, so a refresh of `mc` (which reads `ma`) fails in PostgreSQL 18.6 with
    // `materialized view "ma" has not been populated`. Only `mp` may be refreshed.
    let (_dir, db) = database_with(
        "CREATE TABLE b (x int);\n\
         CREATE MATERIALIZED VIEW ma AS SELECT x FROM b;\n\
         CREATE MATERIALIZED VIEW mc AS SELECT x FROM ma;\n\
         CREATE MATERIALIZED VIEW mp AS SELECT x FROM b;\n\
         REFRESH MATERIALIZED VIEW ma WITH NO DATA;\n",
        "refresh",
    );
    let (exit, out, err) = run(&["pgarbor", "dump", &db]);
    assert_eq!(exit, Exit::OK, "stdout={out}\nstderr={err}");
    let refreshes: Vec<&str> = out.lines().filter(|l| l.starts_with("REFRESH MATERIALIZED VIEW")).collect();
    assert_eq!(refreshes.len(), 1, "stdout={out}");
    assert_eq!(refreshes[0], "REFRESH MATERIALIZED VIEW public.mp;", "stdout={out}");
}

#[test]
fn dump_refreshes_a_view_that_only_has_an_unpopulated_matview_as_its_row_type() {
    // `mb` names the row type of `ma` but reads no row of it, so PostgreSQL 18.6 refreshes `mb`
    // while `ma` stays unpopulated. The row type orders the definitions and does not block the refresh.
    let (_dir, db) = database_with(
        "CREATE TABLE b (x int);\n\
         CREATE MATERIALIZED VIEW ma AS SELECT x FROM b;\n\
         CREATE MATERIALIZED VIEW mb AS SELECT NULL::ma AS value;\n\
         REFRESH MATERIALIZED VIEW ma WITH NO DATA;\n",
        "rowtype",
    );
    let (exit, out, err) = run(&["pgarbor", "dump", &db]);
    assert_eq!(exit, Exit::OK, "stdout={out}\nstderr={err}");
    let refreshes: Vec<&str> = out.lines().filter(|l| l.starts_with("REFRESH MATERIALIZED VIEW")).collect();
    assert_eq!(refreshes, ["REFRESH MATERIALIZED VIEW public.mb;"], "stdout={out}");
}
