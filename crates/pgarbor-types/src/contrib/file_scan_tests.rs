use super::*;

#[test]
fn csv_quoted_fields_doubled_quotes_crlf_and_embedded_newlines() {
    let csv = "\u{feff}id,name,note\r\n1,\"Alice, A.\",\"line1\r\nline2\"\r\n2,\"Bob \"\"B\"\"\",plain\n\n";
    let rows = parse_csv_rows(csv, ',').unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get_key("id"), Some(&Jsonb::String("1".into())));
    assert_eq!(rows[0].get_key("name"), Some(&Jsonb::String("Alice, A.".into())));
    assert_eq!(rows[0].get_key("note"), Some(&Jsonb::String("line1\r\nline2".into())));
    assert_eq!(rows[1].get_key("name"), Some(&Jsonb::String("Bob \"B\"".into())));
    assert_eq!(rows[1].get_key("note"), Some(&Jsonb::String("plain".into())));
}

#[test]
fn csv_duplicate_and_empty_headers_and_ragged_rows_no_overwrite() {
    let csv = "id,,id,id_2\n10,x\n20,y,z,w,extra\n";
    let (headers, rows) = parse_csv_table(csv, ',').unwrap();
    assert_eq!(headers, vec!["id", "col_2", "id_2", "id_2_2"]);
    assert_eq!(rows[0].get_key("id"), Some(&Jsonb::String("10".into())));
    assert_eq!(rows[0].get_key("col_2"), Some(&Jsonb::String("x".into())));
    assert_eq!(rows[0].get_key("id_2"), Some(&Jsonb::Null));
    assert_eq!(rows[1].get_key("id_2_2"), Some(&Jsonb::String("w".into())));
    assert_eq!(rows[1].get_key("col_5"), Some(&Jsonb::String("extra".into())));

    let collide = parse_csv_rows("col_3,a\nfirst,second,third\n", ',').unwrap();
    assert_eq!(collide[0].get_key("col_3"), Some(&Jsonb::String("first".into())));
    assert_eq!(collide[0].get_key("a"), Some(&Jsonb::String("second".into())));
    assert_eq!(collide[0].get_key("col_3_2"), Some(&Jsonb::String("third".into())));
}

#[test]
fn csv_one_col_blank_row_preserved_and_tsv_empty() {
    assert!(parse_csv_rows("", ',').unwrap().is_empty());
    assert!(parse_csv_rows("a,b\n", ',').unwrap().is_empty());
    let single = parse_csv_rows("name\nalice\n\nbob\n", ',').unwrap();
    assert_eq!(single.len(), 3);
    assert_eq!(single[0].get_key("name"), Some(&Jsonb::String("alice".into())));
    assert_eq!(single[1].get_key("name"), Some(&Jsonb::String("".into())));
    assert_eq!(single[2].get_key("name"), Some(&Jsonb::String("bob".into())));
    let rows = parse_csv_rows("k\tv\nalpha\t1\nbeta\t2\n", '\t').unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].get_key("v"), Some(&Jsonb::String("2".into())));
}

#[test]
fn csv_rejects_malformed_quotes_and_bad_delimiter() {
    assert_eq!(parse_csv_rows("a,b\n1,\"unclosed", ',').unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(parse_csv_rows("a,b\n1,\"x\"y", ',').unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(parse_csv_rows("a,b\n1,x\"y", ',').unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert_eq!(parse_csv_rows("a", '"').unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(parse_csv_rows("a\n\0", ',').unwrap_err().sqlstate, SqlState(*b"22P05"));
}

#[test]
fn jsonl_skips_blank_lines_and_reports_line_number() {
    let input = "\n  {\"id\": 1, \"ok\": true}\n   \n{\"id\": 2, \"name\": \"x\"}\r\n\n";
    let rows = parse_jsonl_rows(input).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get_key("ok"), Some(&Jsonb::Bool(true)));
    assert_eq!(rows[1].get_key("name"), Some(&Jsonb::String("x".into())));
    let err = parse_jsonl_rows("{\"ok\":1}\n\n{bad}\n").unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
    assert!(err.message.contains("line 3"), "unexpected error: {}", err.message);
}

#[test]
fn parquet_footer_validation_and_bounds() {
    let footer = b"thrift-meta";
    let mut buf = Vec::new();
    buf.extend_from_slice(PARQUET_MAGIC);
    buf.extend_from_slice(b"row-group-payload");
    buf.extend_from_slice(footer);
    buf.extend_from_slice(&(footer.len() as u32).to_le_bytes());
    buf.extend_from_slice(PARQUET_MAGIC);
    let meta = inspect_parquet_footer(&buf).unwrap();
    assert_eq!(meta.get_key("format"), Some(&Jsonb::String("parquet".into())));
    assert_eq!(meta.get_key("footer_bytes"), Some(&jsonb_u64(footer.len() as u64)));
    assert_eq!(meta.get_key("data_bytes"), Some(&jsonb_u64(b"row-group-payload".len() as u64)));
    assert_eq!(inspect_parquet_footer(b"PAR1PAR1").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    let mut bad_head = buf.clone(); bad_head[0] = b'X';
    assert!(inspect_parquet_footer(&bad_head).unwrap_err().message.contains("leading PAR1"));
    let mut bad_tail = buf.clone(); *bad_tail.last_mut().unwrap() = b'X';
    assert!(inspect_parquet_footer(&bad_tail).unwrap_err().message.contains("trailing PAR1"));
    let mut bad_len = buf; let off = bad_len.len() - 8;
    bad_len[off..off + 4].copy_from_slice(&999u32.to_le_bytes());
    assert!(inspect_parquet_footer(&bad_len).unwrap_err().message.contains("exceeds available"));
}

#[test]
fn path_validation_rejects_empty_and_nul() {
    assert_eq!(validate_path("").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(validate_path("/tmp/a\0b.csv").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert!(validate_path("/tmp/data.csv").is_ok());
}

#[cfg(not(target_arch = "wasm32"))]
struct TempDirGuard(std::path::PathBuf);
#[cfg(not(target_arch = "wasm32"))]
impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("pgarbor-file-scan-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempDirGuard { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn size_row_caps_nonregular_rejection_and_streaming_schema() {
    let dir = TempDirGuard::new("schema");
    let csv_path = dir.0.join("sample.csv");
    std::fs::write(&csv_path, "id,name\n1,alice\n2,bob\n3,carol\n").unwrap();
    assert_eq!(read_file_bytes(csv_path.to_str().unwrap(), 8).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(read_csv_file_with_limits(csv_path.to_str().unwrap(), MAX_FILE_BYTES, 2).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    let schema = inspect_file_schema(csv_path.to_str().unwrap()).unwrap();
    assert_eq!(schema.get_key("format"), Some(&Jsonb::String("csv".into())));
    assert_eq!(schema.get_key("row_count"), Some(&jsonb_u64(3)));

    let jsonl_path = dir.0.join("events.jsonl");
    std::fs::write(&jsonl_path, "{\"id\":1,\"tag\":null}\n{\"id\":2,\"tag\":\"ok\"}\n{\"id\":\"three\"}\n").unwrap();
    assert_eq!(read_jsonl_file_with_limits(jsonl_path.to_str().unwrap(), MAX_FILE_BYTES, 2).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    let schema = inspect_file_schema(jsonl_path.to_str().unwrap()).unwrap();
    assert_eq!(schema.get_key("row_count"), Some(&jsonb_u64(3)));
    let cols = match schema.get_key("columns") { Some(Jsonb::Array(a)) => a, _ => panic!("expected columns") };
    assert_eq!(cols[0].get_key("type"), Some(&Jsonb::String("mixed".into())));
    assert_eq!(cols[1].get_key("type"), Some(&Jsonb::String("string".into())));

    let pq_path = dir.0.join("data.bin");
    let mut pq = Vec::new();
    pq.extend_from_slice(PARQUET_MAGIC); pq.extend_from_slice(b"payload-bytes"); pq.extend_from_slice(b"ftr");
    pq.extend_from_slice(&3u32.to_le_bytes()); pq.extend_from_slice(PARQUET_MAGIC);
    std::fs::write(&pq_path, &pq).unwrap();
    let pq_meta = inspect_file_schema(pq_path.to_str().unwrap()).unwrap();
    assert_eq!(pq_meta.get_key("format"), Some(&Jsonb::String("parquet".into())));
    assert_eq!(pq_meta.get_key("footer_bytes"), Some(&jsonb_u64(3)));

    #[cfg(unix)]
    {
        assert_eq!(read_file_bytes("/dev/null", MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(read_file_bytes(dir.0.to_str().unwrap(), MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState::WRONG_OBJECT_TYPE);
        let fifo = dir.0.join("pipe.csv");
        if std::process::Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success()) {
            assert_eq!(read_file_bytes(fifo.to_str().unwrap(), MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState::WRONG_OBJECT_TYPE);
        }
        let sym = dir.0.join("link.csv");
        if std::os::unix::fs::symlink(&csv_path, &sym).is_ok() {
            assert_eq!(read_file_bytes(sym.to_str().unwrap(), MAX_FILE_BYTES).unwrap_err().sqlstate, SqlState(*b"58P01"));
        }
        assert_ne!(O_NONBLOCK, 0);
        assert_ne!(O_NOFOLLOW, 0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn estimate_jsonb_bytes_accounts_for_big_numeric_and_object_slots() {
    let small = parse_jsonb("1").unwrap();
    let huge_digits = "9".repeat(10_000);
    let huge = parse_jsonb(&huge_digits).unwrap();
    let small_est = estimate_jsonb_bytes(&small);
    let huge_est = estimate_jsonb_bytes(&huge);
    assert!(huge_est > small_est + 4000, "huge={huge_est} small={small_est}");

    let pairs: Vec<(String, Jsonb)> = (0..16)
        .map(|i| (format!("k{i}"), Jsonb::Null))
        .collect();
    let obj = Jsonb::object_from_pairs(pairs);
    let obj_est = estimate_jsonb_bytes(&obj);
    let min_inline = 16 * (std::mem::size_of::<String>() + std::mem::size_of::<Jsonb>());
    assert!(obj_est > min_inline, "obj_est={obj_est} min_inline={min_inline}");
}
