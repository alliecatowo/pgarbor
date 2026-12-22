//! `ON_ERROR ignore` skips conversion failures, never malformed input encoding.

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
fn copy_on_error_ignore_rejects_invalid_encoding() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE c(a text, b int)");
    let cases: [(&str, &[u8], &str); 5] = [
        ("", b"\\377\t1\n", "0xff"),
        ("", b"\\000\t1\n", "0x00"),
        ("", b"a\t1\t\\303(\n", "0xc3 0x28"),
        ("", b"\xff\t1\n", "0xff"),
        (", format csv", b"\xff,x\n", "0xff"),
    ];
    for (format, data, bytes) in cases {
        s.set_copy_channel(Some(Box::new(Input(VecDeque::from([data.to_vec()])))));
        let sql = format!("COPY c FROM STDIN WITH (on_error ignore{format})");
        let err = s.simple_query(&sql).expect_err("invalid encoding aborts");
        assert_eq!(err.sqlstate.code(), "22021", "{data:?}");
        assert_eq!(err.message, format!("invalid byte sequence for encoding \"UTF8\": {bytes}"));
    }
    assert!(rows(&mut s, "SELECT * FROM c").is_empty());
    // A valid escape still loads, and a conversion failure is still skipped.
    s.set_copy_channel(Some(Box::new(Input(VecDeque::from([b"\\303\\251\t1\nx\tbad\n".to_vec()])))));
    execute(&mut s, "COPY c FROM STDIN WITH (on_error ignore)");
    assert_eq!(rows(&mut s, "SELECT * FROM c"), [[Datum::Text("é".into()), Datum::Int4(1)]]);
}
