use super::*;

/// Minimal RFC 8259 syntax checker (tests only): accepts exactly one JSON value.
struct JsonCheck<'a> {
    b: &'a [u8],
    i: usize,
}

impl JsonCheck<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> std::result::Result<(), String> {
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at byte {}", c as char, self.i))
        }
    }

    fn literal(&mut self, word: &[u8]) -> std::result::Result<(), String> {
        if self.b[self.i..].starts_with(word) {
            self.i += word.len();
            Ok(())
        } else {
            Err(format!("bad literal at byte {}", self.i))
        }
    }

    fn number(&mut self) -> std::result::Result<(), String> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == start { Err(format!("bad number at byte {start}")) } else { Ok(()) }
    }

    fn string(&mut self) -> std::result::Result<(), String> {
        self.eat(b'"')?;
        loop {
            match self.peek() {
                None => return Err("unterminated string".to_string()),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b'\\') => {
                    self.i += 1;
                    match self.peek() {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => self.i += 1,
                        Some(b'u') => {
                            self.i += 1;
                            for _ in 0..4 {
                                match self.peek() {
                                    Some(h) if h.is_ascii_hexdigit() => self.i += 1,
                                    _ => return Err(format!("bad \\u escape at byte {}", self.i)),
                                }
                            }
                        }
                        _ => return Err(format!("bad escape at byte {}", self.i)),
                    }
                }
                Some(c) if c < 0x20 => return Err(format!("raw control byte at {}", self.i)),
                Some(_) => self.i += 1,
            }
        }
    }

    fn array(&mut self) -> std::result::Result<(), String> {
        self.eat(b'[')?;
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.value()?;
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.i)),
            }
        }
    }

    fn object(&mut self) -> std::result::Result<(), String> {
        self.eat(b'{')?;
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.ws();
            self.string()?;
            self.ws();
            self.eat(b':')?;
            self.value()?;
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.i)),
            }
        }
    }

    fn value(&mut self) -> std::result::Result<(), String> {
        self.ws();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string(),
            Some(b't') => self.literal(b"true"),
            Some(b'f') => self.literal(b"false"),
            Some(b'n') => self.literal(b"null"),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            _ => Err(format!("unexpected byte at {}", self.i)),
        }
    }
}

fn assert_valid_json(text: &str) {
    let mut p = JsonCheck { b: text.as_bytes(), i: 0 };
    p.value().unwrap_or_else(|e| panic!("invalid JSON ({e}): {text}"));
    p.ws();
    assert_eq!(p.i, text.len(), "trailing bytes in JSON: {text}");
}

#[test]
fn panic_becomes_xx000_and_does_not_unwind() {
    let r: Outcome<()> = guard(|| -> Outcome<()> { panic!("boom") });
    let e = r.unwrap_err();
    assert_eq!(e.sqlstate, "XX000");
    assert_eq!(e.code, 1);
    assert_eq!(e.message, "internal error");
    assert_eq!(e.detail.as_deref(), Some("boom"));
}

#[test]
fn json_string_escaping() {
    let mut out = String::new();
    write_json_string(&mut out, "a\"b\\c\n\u{1}\u{7f}é");
    assert_eq!(out, "\"a\\\"b\\\\c\\u000a\\u0001\u{7f}é\"");
    assert_valid_json(&out);
}

#[test]
fn json_document_shape_and_nulls() {
    let results = vec![
        FfiResult {
            columns: vec!["a".to_string(), "?column?".to_string()],
            column_type_oids: vec![23, 2278],
            rows: vec![vec![Some("1".to_string()), None], vec![Some("x\ty".to_string()), None]],
            tag: "SELECT 2".to_string(),
            notices: Vec::new(),
        },
        FfiResult { tag: "CREATE TABLE".to_string(), ..FfiResult::default() },
    ];
    let json = results_to_json(&results);
    assert_valid_json(&json);
    assert_eq!(
        json,
        "[{\"columns\":[{\"name\":\"a\",\"type_oid\":23},{\"name\":\"?column?\",\"type_oid\":2278}],\
         \"rows\":[[\"1\",null],[\"x\\u0009y\",null]],\"tag\":\"SELECT 2\"},\
         {\"columns\":[],\"rows\":[],\"tag\":\"CREATE TABLE\"}]"
    );
    assert_valid_json("[]");
    assert_valid_json(&results_to_json(&[]));
}

#[test]
fn unknown_open_flags_are_rejected_before_the_engine() {
    let e = db_open("unused.pga", 0x80).unwrap_err();
    assert_eq!(e.sqlstate, "22023");
    let e = db_open("", FLAG_IN_MEMORY | FLAG_READ_ONLY).unwrap_err();
    assert_eq!(e.sqlstate, "22023");
}

#[test]
fn unknown_handles_are_08003() {
    assert_eq!(txn_status(u64::MAX).unwrap_err().sqlstate, "08003");
    assert_eq!(session_close(0).unwrap_err().sqlstate, "08003");
    assert_eq!(db_close(0).unwrap_err().sqlstate, "08003");
    assert_eq!(exec(7, "select 1").unwrap_err().sqlstate, "08003");
    assert_eq!(branch_list(7).unwrap_err().sqlstate, "08003");
}

#[test]
fn fatal_and_panic_severities_map_to_codes() {
    let fatal = PgError::new(SqlState(*b"57P01"), "x").with_severity(pgarbor_common::Severity::Fatal);
    assert_eq!(FfiError::from(fatal).code, 2);
    let panic = PgError::new(SqlState::INTERNAL_ERROR, "x").with_severity(pgarbor_common::Severity::Panic);
    assert_eq!(FfiError::from(panic).code, 3);
    assert_eq!(version(), "18.7");
}

#[test]
fn exec_select_columns_and_nulls() {
    let db = db_open("", FLAG_IN_MEMORY).unwrap();
    let s = session_open(db, "main", "postgres", "postgres").unwrap();
    let results = exec(s, "select 1 as a, null").unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].columns, vec!["a".to_string(), "?column?".to_string()]);
    assert_eq!(results[0].rows, vec![vec![Some("1".to_string()), None]]);
    session_close(s).unwrap();
    db_close(db).unwrap();
}

#[test]
fn sql_error_carries_sqlstate() {
    let db = db_open("", FLAG_IN_MEMORY).unwrap();
    let s = session_open(db, "main", "postgres", "postgres").unwrap();
    let e = exec(s, "select 1/0").unwrap_err();
    assert_eq!(e.sqlstate, "22012");
    let (partial, err) = exec_partial(s, "select 1; select 1/0; select 2").unwrap();
    assert_eq!(partial.len(), 1);
    assert_eq!(err.unwrap().sqlstate, "22012");
    session_close(s).unwrap();
    db_close(db).unwrap();
}

#[test]
fn exec_json_is_valid_json() {
    let db = db_open("", FLAG_IN_MEMORY).unwrap();
    let s = session_open(db, "main", "postgres", "postgres").unwrap();
    let json = exec_json(s, "select 'a\"b' as t, null as n; create table j(x int)").unwrap();
    assert_valid_json(&json);
    session_close(s).unwrap();
    db_close(db).unwrap();
}

#[test]
fn exec_params_binds_text_values() {
    let db = db_open("", FLAG_IN_MEMORY).unwrap();
    let s = session_open(db, "main", "postgres", "postgres").unwrap();
    let r = exec_params(s, "select $1::int + 1 as v, $2::text as t", &[Some("41".to_string()), None]).unwrap();
    assert_eq!(r.rows, vec![vec![Some("42".to_string()), None]]);
    assert_eq!(r.tag, "SELECT 1");
    let bound = exec_params_json(s, "select $1::int + 1 as v, $2::text as t", &[Some("41".to_string()), None]);
    assert_eq!(bound, Ok(results_to_json(&[r])));
    session_close(s).unwrap();
    db_close(db).unwrap();
}

#[test]
fn branch_diff_reset_undo_and_compact() {
    let db = db_open("", FLAG_IN_MEMORY).unwrap();
    branch_create(db, "feat", "main").unwrap();
    let s = session_open(db, "feat", "postgres", "postgres").unwrap();
    exec(s, "CREATE TABLE feat_t(id int primary key); INSERT INTO feat_t VALUES (1)").unwrap();
    session_close(s).unwrap();

    let diff = branch_diff_json(db, "feat", Some("main")).unwrap();
    assert_valid_json(&diff);
    assert!(diff.contains("\"public.feat_t\""), "diff = {diff}");
    assert!(diff.contains("+ table public.feat_t"), "diff = {diff}");

    let backup = branch_undo(db, "feat", Some("main"), Some("feat-bak")).unwrap();
    assert_eq!(backup, "feat-bak");
    assert!(branch_list(db).unwrap().contains(&"feat-bak".to_string()));

    let s = session_open(db, "feat", "postgres", "postgres").unwrap();
    assert!(exec(s, "SELECT * FROM feat_t").is_err());
    session_close(s).unwrap();

    branch_reset(db, "feat", "feat-bak").unwrap();
    let s = session_open(db, "feat", "postgres", "postgres").unwrap();
    assert_eq!(exec(s, "SELECT count(*) FROM feat_t").unwrap()[0].rows, vec![vec![Some("1".to_string())]]);
    session_close(s).unwrap();

    compact(db).unwrap();
    db_close(db).unwrap();
}
