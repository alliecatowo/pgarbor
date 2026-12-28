//! Executing a finished portal again. Observed on PostgreSQL 18.6: only a portal that returns rows
//! can be run again.

use crate::support;

use pgarbor::{Database, PortalStatus, Session};
use support::{execute, session};

fn twice(s: &mut Session, sql: &str) -> Result<PortalStatus, String> {
    s.parse("", sql, &[]).expect(sql);
    s.bind("", "", &[], &[], &[]).expect(sql);
    s.execute("", 0).expect(sql);
    let again = s.execute("", 0).map(|out| out.status).map_err(|e| e.message.clone());
    s.sync().expect("sync");
    again
}

#[test]
fn a_finished_command_cannot_be_run_again() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(v int)");
    let complete = |tag: &str| Ok(PortalStatus::Complete { tag: tag.into() });
    assert_eq!(twice(&mut s, "INSERT INTO t VALUES (1)"), Err("portal \"\" cannot be run".into()));
    assert_eq!(twice(&mut s, "CHECKPOINT"), Err("portal \"\" cannot be run".into()));
    assert_eq!(twice(&mut s, "INSERT INTO t VALUES (1) RETURNING v"), complete("INSERT 0 0"));
    assert_eq!(twice(&mut s, "SELECT v FROM t"), complete("SELECT 0"));
    assert_eq!(twice(&mut s, "SHOW work_mem"), complete("SHOW"));
}
