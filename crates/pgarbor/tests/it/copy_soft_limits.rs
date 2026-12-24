//! `COPY ... ON_ERROR ignore` skips a value over a size limit of its type (54000) and one that names a
//! missing schema (3F000), as PostgreSQL 18.7 does.

use std::collections::VecDeque;

use crate::support;

use pgarbor::{CopyChannel, CopyDirection, Database};
use pgarbor_common::Result;
use pgarbor_types::Datum;
use support::{execute, rows, session};

struct Input(VecDeque<Vec<u8>>);

impl CopyChannel for Input {
    fn start(&mut self, _direction: CopyDirection, _binary: bool, _columns: usize) -> Result<()> {
        Ok(())
    }
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.0.pop_front())
    }
    fn write_chunk(&mut self, _data: &[u8]) -> Result<()> {
        Ok(())
    }
}

#[test]
fn on_error_ignore_skips_size_limits_and_missing_schemas() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let long = "a".repeat(3000);
    for (i, (ty, bad, good)) in [
        ("tsquery", long.as_str(), "x"),
        ("tsvector", long.as_str(), "x"),
        ("int[]", "{{{{{{{1}}}}}}}", "{1}"),
        ("regnamespace", "nosuch", "public"),
    ]
    .into_iter()
    .enumerate()
    {
        s.simple_query(&format!("CREATE TABLE t{i} (v {ty})")).unwrap();
        let data = format!("{bad}\n{good}\n");
        s.set_copy_channel(Some(Box::new(Input(VecDeque::from([data.into_bytes()])))));
        s.simple_query(&format!("COPY t{i} FROM STDIN (ON_ERROR ignore)")).unwrap();
        assert_eq!(rows(&mut s, &format!("SELECT count(*) FROM t{i}")), [vec![Datum::Int8(1)]], "{ty}");
    }
}
