use super::*;
use super::exec::exec_copy_from;
use super::parse::{csv_field_into, escape_text_into, parse_text, unescape_text};
use pgarbor_catalog::model::RelKind;
use pgarbor_common::Oid;
use pgarbor_sql::ir::stmt::CopyLogVerbosity;
use pgarbor_types::text::encoding::TextCodec;
use pgarbor_types::TypeId;
use std::collections::VecDeque;

/// In SJIS the second byte of a character can be a backslash (PostgreSQL 18.7 converts before it splits).
#[test]
fn a_backslash_inside_a_character_is_not_one() {
    let o = CopyOptions { encoding: Some("sjis".into()), ..opts(CopyFormat::Text) };
    let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
    let line = b"\x95\x5c\t\x95\x5c\n";
    let Ok(Some((Parsed::Row(fields), used, _))) = parse_text(line, true, &fmt, fmt.embeds_ascii()) else {
        panic!("no row")
    };
    assert_eq!((fields.len(), used), (2, line.len()));
    let mut out = Vec::new();
    escape_text_into(&mut out, b"\x95\x5c\\", &fmt);
    assert_eq!(out, b"\x95\x5c\\\\");
}

#[test]
fn end_marker_must_be_alone_on_its_line() {
    let o = opts(CopyFormat::Text);
    let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
    for bad in [&b"\\.junk\n"[..], b"1\\.\n"] {
        let e = parse_text(bad, true, &fmt, None).map(|_| ()).unwrap_err();
        assert_eq!(e.message, "end-of-copy marker is not alone on its line");
    }
    assert!(matches!(parse_text(b"\\.\n", true, &fmt, None), Ok(Some((Parsed::Eod, 3, _)))));
    assert!(matches!(parse_text(b"a\\\\.\n", true, &fmt, None), Ok(Some((Parsed::Row(_), _, _)))));
}

/// Channel that hands out its input in fixed-size pieces (chunk-boundary tests).
struct Chunks {
    pieces: VecDeque<Vec<u8>>,
    out: Vec<u8>,
}

impl Chunks {
    fn split(data: &[u8], size: usize) -> Chunks {
        Chunks { pieces: data.chunks(size).map(|c| c.to_vec()).collect(), out: Vec::new() }
    }
}

impl CopyChannel for Chunks {
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.pieces.pop_front())
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.out.extend_from_slice(data);
        Ok(())
    }
}

fn opts(format: CopyFormat) -> CopyOptions {
    let (delim, null, quote) = match format {
        CopyFormat::Csv => (',', String::new(), '"'),
        _ => ('\t', "\\N".to_string(), '"'),
    };
    CopyOptions {
        format,
        delimiter: delim,
        null_string: null,
        header: false,
        quote,
        escape: quote,
        force_quote_all: false,
        convert_selectively: None,
        force_quote: Vec::new(),
        force_not_null: Vec::new(),
        force_null: Vec::new(),
        encoding: None,
        freeze: false,
        default_string: None,
        header_match: false,
        on_error_ignore: false,
        log_verbosity: CopyLogVerbosity::Default,
        reject_limit: None,
    }
}

/// All records of `data` read through `chan` (chunked), as decoded field bytes (`None` = NULL).
fn read_all(data: &[u8], chunk: usize, o: &CopyOptions, ncols: usize) -> Result<Vec<Vec<Option<Vec<u8>>>>> {
    let fmt = Fmt::new(o, TextCodec::default())?;
    let mut chan = Chunks::split(data, chunk);
    let mut reader = Reader::new(true);
    if fmt.format == CopyFormat::Binary {
        reader.read_binary_header(&mut chan)?;
    }
    let mut rows = Vec::new();
    while let Some(p) = reader.next_record(&mut chan, &fmt, ncols)? {
        match p {
            Parsed::Eod => break,
            Parsed::Row(fields) => rows.push(
                fields
                    .into_iter()
                    .map(|f| if f.null_candidate && !f.quoted { None } else { Some(f.bytes) })
                    .collect(),
            ),
        }
    }
    Ok(rows)
}

fn s(v: &str) -> Option<Vec<u8>> {
    Some(v.as_bytes().to_vec())
}

/// PostgreSQL 18.6: every empty line is a row of a table without columns.
#[test]
fn a_table_without_columns_takes_empty_lines() {
    for format in [CopyFormat::Text, CopyFormat::Csv] {
        let o = opts(format);
        assert_eq!(read_all(b"\n\n", 1, &o, 0).expect("rows"), vec![Vec::new(), Vec::new()]);
        assert_eq!(read_all(b"\n", 1, &o, 1).expect("rows").first().map(Vec::len), Some(1));
        assert_eq!(read_all(b"a\n", 1, &o, 0).expect("rows").first().map(Vec::len), Some(1));
    }
}

#[test]
fn unescape_text_rules() {
    assert_eq!(unescape_text(b"a\\tb"), b"a\tb".to_vec());
    assert_eq!(unescape_text(b"\\b\\f\\n\\r\\v"), vec![8, 12, b'\n', b'\r', 11]);
    assert_eq!(unescape_text(b"\\x41\\x4"), b"A\x04".to_vec());
    assert_eq!(unescape_text(b"\\xg"), b"xg".to_vec());
    assert_eq!(unescape_text(b"\\101\\0"), b"A\0".to_vec());
    assert_eq!(unescape_text(b"\\\\\\q"), b"\\q".to_vec());
    assert_eq!(unescape_text(b"abc\\"), b"abc\\".to_vec());
}

#[test]
fn text_output_escapes() {
    let o = opts(CopyFormat::Text);
    let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
    let mut out = Vec::new();
    escape_text_into(&mut out, b"a\tb\\c\nd", &fmt);
    assert_eq!(out, b"a\\tb\\\\c\\nd".to_vec());
    let mut out = Vec::new();
    escape_text_into(&mut out, b"x,y", &fmt);
    assert_eq!(out, b"x,y".to_vec());
}

#[test]
fn text_round_trip_null_and_columns() {
    let o = opts(CopyFormat::Text);
    let rows = read_all(b"1\tfoo\n2\t\\N\n", 1000, &o, 2).unwrap();
    assert_eq!(rows, vec![vec![s("1"), s("foo")], vec![s("2"), None]]);
}

#[test]
fn text_chunk_boundaries_do_not_change_result() {
    let o = opts(CopyFormat::Text);
    let data = b"ab\\\ncd\t\\N\nlast\tx\\\ty\n";
    let whole = read_all(data, data.len(), &o, 2).unwrap();
    for size in 1..=data.len() {
        assert_eq!(read_all(data, size, &o, 2).unwrap(), whole, "chunk size {size}");
    }
    assert_eq!(whole.len(), 2);
}

#[test]
fn text_end_marker_stops_input() {
    let o = opts(CopyFormat::Text);
    let rows = read_all(b"a\nb\n\\.\nignored\n", 3, &o, 1).unwrap();
    assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
}

#[test]
fn literal_carriage_return_is_rejected() {
    let o = opts(CopyFormat::Text);
    let err = read_all(b"a\nb\rc\n", 100, &o, 1).unwrap_err();
    assert_eq!(err.message, "literal carriage return found in data");
    let err = read_all(b"a\r\nb\n", 100, &o, 1).unwrap_err();
    assert_eq!(err.message, "literal newline found in data");
}

#[test]
fn end_marker_is_data_in_csv() {
    let o = opts(CopyFormat::Csv);
    let rows = read_all(b"a\n\\.\nb\n", 3, &o, 1).unwrap();
    assert_eq!(rows, vec![vec![s("a")], vec![s("\\.")], vec![s("b")]]);
}

#[test]
fn csv_quotes_and_embedded_newlines() {
    let o = opts(CopyFormat::Csv);
    let rows = read_all(b"\"a,b\",\"c\"\"d\"\n\"multi\nline\",\n", 2, &o, 2).unwrap();
    assert_eq!(rows, vec![vec![s("a,b"), s("c\"d")], vec![s("multi\nline"), None]]);
}

#[test]
fn csv_quoted_null_is_not_null() {
    let o = opts(CopyFormat::Csv);
    let rows = read_all(b"\"\",x\n", 100, &o, 2).unwrap();
    assert_eq!(rows, vec![vec![s(""), s("x")]]);
}

#[test]
fn csv_output_quoting_round_trip() {
    let o = opts(CopyFormat::Csv);
    let fmt = Fmt::new(&o, TextCodec::default()).unwrap();
    let mut out = Vec::new();
    csv_field_into(&mut out, b"a,b\nc\"d", false, false, &fmt);
    assert_eq!(out, b"\"a,b\nc\"\"d\"".to_vec());
    let mut out = Vec::new();
    csv_field_into(&mut out, b"", false, false, &fmt);
    assert_eq!(out, b"\"\"".to_vec());
    let mut out = Vec::new();
    csv_field_into(&mut out, b"plain", false, false, &fmt);
    assert_eq!(out, b"plain".to_vec());
    let mut out = Vec::new();
    csv_field_into(&mut out, b"\\.", false, true, &fmt);
    assert_eq!(out, b"\"\\.\"".to_vec());
}

#[test]
fn binary_round_trip_layout() {
    let o = opts(CopyFormat::Binary);
    let mut data = Vec::new();
    data.extend_from_slice(BIN_SIGNATURE);
    data.extend_from_slice(&0u32.to_be_bytes());
    data.extend_from_slice(&0u32.to_be_bytes());
    data.extend_from_slice(&2i16.to_be_bytes());
    data.extend_from_slice(&4i32.to_be_bytes());
    data.extend_from_slice(&7i32.to_be_bytes());
    data.extend_from_slice(&(-1i32).to_be_bytes());
    data.extend_from_slice(&(-1i16).to_be_bytes());
    let rows = read_all(&data, 5, &o, 2).unwrap();
    assert_eq!(rows, vec![vec![Some(7i32.to_be_bytes().to_vec()), None]]);
}

#[test]
fn binary_bad_signature_is_22p04() {
    let o = opts(CopyFormat::Binary);
    let err = read_all(b"NOTPGCOPY-------------", 100, &o, 1).unwrap_err();
    assert_eq!(err.message, "COPY file signature not recognized");
}

#[test]
fn binary_field_count_mismatch() {
    let o = opts(CopyFormat::Binary);
    let mut data = Vec::new();
    data.extend_from_slice(BIN_SIGNATURE);
    data.extend_from_slice(&0u32.to_be_bytes());
    data.extend_from_slice(&0u32.to_be_bytes());
    data.extend_from_slice(&3i16.to_be_bytes());
    let err = read_all(&data, 100, &o, 2).unwrap_err();
    assert_eq!(err.message, "row field count is 3, expected 2");
}

#[test]
fn copy_from_where_tableoid_filters_rows() -> Result<()> {
    use std::cell::Cell;
    use pgarbor_catalog::builtin::PUBLIC_NAMESPACE;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::Persistence;
    use pgarbor_catalog::testing;
    use pgarbor_sql::binder::context::{BindContext, BindSession};
    use pgarbor_sql::ir::BoundStatement;
    use pgarbor_types::context::IoConfig;

    use crate::context::{NoGuc, NoServices};
    use crate::memtxn::MemTxn;

    let (mut kv, env) = testing::bootstrapped()?;
    let mut table_oid: Oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateTableSpec {
            namespace: PUBLIC_NAMESPACE,
            name: "t_copy_oid".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        table_oid = t
            .create_table(&spec)?
            .ok_or_else(|| PgError::internal("create_table returned no table"))?
            .table;
        Ok(())
    })?;

    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let mut txn = MemTxn::new();

    let run_copy = |txn: &mut MemTxn, sql: &str, data: &[u8]| -> Result<ExecResult> {
        let raw = pgarbor_sql::parse(sql)?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::binder::bind(&raw[0], &ctx)?;
        let BoundStatement::Copy(c) = bound.statement else {
            panic!("expected BoundStatement::Copy");
        };
        let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(txn, se);
        let mut chan = Chunks::split(data, 1024);
        exec_copy_from(&mut cx, &c, &mut chan)
    };

    // Matching tableoid inserts both rows.
    let eq_sql = format!("COPY t_copy_oid FROM STDIN WHERE tableoid = {table_oid}");
    let res = run_copy(&mut txn, &eq_sql, b"1\n2\n\\.\n")?;
    assert_eq!(res.tag(), "COPY 2");

    // Non-matching tableoid filters out all rows.
    let ne_sql = format!("COPY t_copy_oid FROM STDIN WHERE tableoid <> {table_oid}");
    let res = run_copy(&mut txn, &ne_sql, b"3\n4\n\\.\n")?;
    assert_eq!(res.tag(), "COPY 0");

    // Nested expression containing tableoid (COALESCE + AND) filters properly.
    let nested_sql = format!("COPY t_copy_oid FROM STDIN WHERE COALESCE(tableoid, 0) = {table_oid} AND a > 10");
    let res = run_copy(&mut txn, &nested_sql, b"5\n15\n25\n\\.\n")?;
    assert_eq!(res.tag(), "COPY 2");

    Ok(())
}
