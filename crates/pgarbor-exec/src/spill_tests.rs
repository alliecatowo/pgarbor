    use super::*;

    #[test]
    fn run_writer_reader_roundtrip_and_drop_cleanup() {
        let disk = SpillDiskUsage::new();
        let mut w = SpillRunWriter::create(disk.clone(), false).expect("create run");
        let rows = vec![
            vec![Datum::Int4(1), Datum::Text("alpha".to_string())],
            vec![Datum::Null, Datum::Int8(42)],
            vec![Datum::Int4(3), Datum::Text("gamma".to_string())],
        ];
        for r in &rows {
            w.push(r).expect("push");
        }
        assert!(disk.current_bytes() > 0);
        let peak = disk.peak_bytes();
        assert_eq!(peak, disk.current_bytes());

        let mut reader = w.finish().expect("finish");
        assert_eq!(reader.rows(), 3);
        let mut out = Vec::new();
        while let Some(r) = reader.next().expect("next") {
            out.push(r);
        }
        assert_eq!(out, rows);
        reader.rewind().expect("rewind");
        assert_eq!(reader.next().expect("first after rewind"), Some(rows[0].clone()));

        drop(reader);
        assert_eq!(disk.current_bytes(), 0);
        assert_eq!(disk.peak_bytes(), peak);
    }

    #[test]
    fn run_random_access_backward_roundtrip() {
        let disk = SpillDiskUsage::new();
        let mut w = SpillRunWriter::create(disk.clone(), true).expect("create random run");
        let rows = vec![
            vec![Datum::Int4(10)],
            vec![Datum::Int4(20), Datum::Text("middle".to_string())],
            vec![Datum::Int4(30)],
        ];
        for r in &rows {
            w.push(r).expect("push");
        }
        let mut reader = w.finish().expect("finish");
        assert_eq!(reader.next().expect("0"), Some(rows[0].clone()));
        assert_eq!(reader.next().expect("1"), Some(rows[1].clone()));
        assert_eq!(reader.next().expect("2"), Some(rows[2].clone()));
        assert_eq!(reader.next().expect("eof"), None);
        assert_eq!(reader.prev().expect("p2"), Some(rows[2].clone()));
        assert_eq!(reader.prev().expect("p1"), Some(rows[1].clone()));
        assert_eq!(reader.prev().expect("p0"), Some(rows[0].clone()));
        assert_eq!(reader.prev().expect("bof"), None);
        drop(reader);
        assert_eq!(disk.current_bytes(), 0);
    }

    #[test]
    fn batch_writer_reader_roundtrip_and_drop_cleanup() {
        let disk = SpillDiskUsage::new();
        let mut w = SpillBatchWriter::create(disk.clone()).expect("create batch");
        w.push(0x1234_5678, &[Datum::Int4(1), Datum::Text("a".to_string())]).expect("p1");
        w.push(0xdead_beef, &[Datum::Int4(2), Datum::Null]).expect("p2");
        assert_eq!(w.tuples(), 2);
        let peak = disk.peak_bytes();
        assert!(peak > 0);
        let mut r = w.finish().expect("finish");
        assert_eq!(
            r.next().expect("n1"),
            Some((0x1234_5678, vec![Datum::Int4(1), Datum::Text("a".to_string())]))
        );
        assert_eq!(r.next().expect("n2"), Some((0xdead_beef, vec![Datum::Int4(2), Datum::Null])));
        assert_eq!(r.next().expect("eof"), None);
        drop(r);
        assert_eq!(disk.current_bytes(), 0);
        assert_eq!(disk.peak_bytes(), peak);
    }

    #[test]
    fn merge_order_and_hash_partitions_match_pg_bounds() {
        assert_eq!(tuplesort_merge_order(64 << 10), MIN_MERGE_ORDER);
        assert_eq!(tuplesort_merge_order(4 << 20), 15);
        assert_eq!(tuplesort_merge_order(1 << 30), MAX_MERGE_ORDER);

        let (parts, bits) = hash_choose_num_partitions(25000.0, 48.0, 0, 128 << 10);
        assert_eq!(parts, 4);
        assert_eq!(bits, 2);
        assert_eq!(hash_agg_mem_limit(128 << 10, 4), (128 << 10) * 3 / 4);
    }

    #[test]
    fn parse_kb_guc_handles_special_and_unit_values() {
        assert_eq!(parse_kb_guc("-1"), None);
        assert_eq!(parse_kb_guc("0"), Some(0));
        assert_eq!(parse_kb_guc("64kB"), Some(64 * 1024));
        assert_eq!(parse_kb_guc("64"), Some(64 * 1024));
        assert_eq!(parse_kb_guc("1MB"), Some(1024 * 1024));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn temp_file_limit_and_log_temp_files_and_iocounts() {
        let logs: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let logs_sink = Rc::clone(&logs);
        let sink: Rc<dyn Fn(&str)> = Rc::new(move |msg| logs_sink.borrow_mut().push(msg.to_string()));

        // temp_file_limit = 0 forbids any temp file bytes with SQLSTATE 53400.
        let zero_disk = SpillDiskUsage::with_test_policy(Some(0), None, Rc::clone(&sink));
        let mut zw = SpillRunWriter::create(zero_disk.clone(), false).expect("create");
        let err = zw.push(&[Datum::Int4(1)]).expect_err("limit 0");
        assert_eq!(err.sqlstate.code(), "53400");
        assert_eq!(err.message, "temporary file size exceeds temp_file_limit (0kB)");
        drop(zw);
        assert_eq!(zero_disk.current_bytes(), 0);
        assert_eq!(ACTIVE_TEMP_BYTES.with(Cell::get), 0);

        // Enforce a 1 KiB limit, verify log_temp_files threshold & IoCounts delta.
        let before = pgarbor_common::iocounts::current();
        let disk = SpillDiskUsage::with_test_policy(Some(1024), Some(0), Rc::clone(&sink));
        let mut w = SpillRunWriter::create(disk.clone(), false).expect("create");
        let payload = Datum::Text("x".repeat(600));
        let written = w.push(&[payload.clone()]).expect("fits in 1 KiB") as u64;
        let err = w.push(&[payload]).expect_err("exceeds 1 KiB");
        assert_eq!(err.sqlstate.code(), "53400");
        assert_eq!(err.message, "temporary file size exceeds temp_file_limit (1kB)");

        // Finish transfers ownership cleanly (no double-count in IoCounts or logs).
        let r = w.finish().expect("finish");
        assert!(logs.borrow().is_empty());
        drop(r);
        let after = pgarbor_common::iocounts::current();
        assert_eq!(after.temp_files - before.temp_files, 1);
        assert_eq!(after.temp_bytes - before.temp_bytes, written);
        assert_eq!(disk.current_bytes(), 0);
        assert_eq!(ACTIVE_TEMP_BYTES.with(Cell::get), 0);
        let logged = logs.borrow();
        assert_eq!(logged.len(), 1);
        assert!(logged[0].starts_with("LOG:  temporary file: path \"pg_temp/spill-"));
        assert!(logged[0].ends_with(&format!(", size {written}")));
        drop(logged);

        // Below log_temp_files threshold emits no log line.
        logs.borrow_mut().clear();
        let quiet = SpillDiskUsage::with_test_policy(None, Some(1024 * 1024), Rc::clone(&sink));
        let mut qw = SpillBatchWriter::create(quiet).expect("create");
        qw.push(1, &[Datum::Int4(7)]).expect("push");
        drop(qw.finish().expect("finish"));
        assert!(logs.borrow().is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn arena_multiplexes_many_concurrent_runs_and_closes_on_drop() {
        let disk = SpillDiskUsage::new();
        assert!(!disk.arena_open());
        let mut readers = Vec::new();
        for i in 0..300i32 {
            let mut w = SpillRunWriter::create(disk.clone(), false).expect("create");
            w.push(&[Datum::Int4(i), Datum::Text(format!("row-{i}"))]).expect("push");
            readers.push(w.finish().expect("finish"));
        }
        assert!(disk.arena_open());
        for (i, r) in readers.iter_mut().enumerate() {
            let row = r.next().expect("read").expect("row");
            assert_eq!(row, vec![Datum::Int4(i as i32), Datum::Text(format!("row-{i}"))]);
            assert_eq!(r.next().expect("eof"), None);
        }
        drop(readers);
        assert!(!disk.arena_open());
        assert_eq!(disk.current_bytes(), 0);
        assert_eq!(ACTIVE_TEMP_BYTES.with(Cell::get), 0);
    }
