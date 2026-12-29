use super::*;
    use pgarbor_types::context::{IoConfig, TestSession};
    use pgarbor_types::registry::builtin_env;

    fn peers_of(ints: &[i32]) -> Peers {
        let vals: Vec<Vec<Datum>> = ints.iter().map(|v| vec![Datum::Int4(*v)]).collect();
        compute_peers(builtin_env(), &[(TypeId::INT4, 0)], &vals).expect("peer groups")
    }

    fn rows_frame(i: usize, len: usize, s: Bd, e: Bd) -> (usize, usize) {
        (rows_pos(&s, i, len, true).expect("start"), rows_pos(&e, i, len, false).expect("end"))
    }

    #[test]
    fn rows_sliding_one_preceding_one_following() {
        let pre = || Bd::Pre(Datum::Int8(1), TypeId::INT8);
        let fol = || Bd::Fol(Datum::Int8(1), TypeId::INT8);
        let expect = [(0, 2), (0, 3), (1, 4), (2, 5), (3, 5)];
        for (i, want) in expect.iter().enumerate() {
            assert_eq!(rows_frame(i, 5, pre(), fol()), *want, "row {i}");
        }
    }

    #[test]
    fn rows_unbounded_and_current_row() {
        assert_eq!(rows_frame(2, 5, Bd::UnPre, Bd::Cur), (0, 3));
        assert_eq!(rows_frame(2, 5, Bd::Cur, Bd::UnFol), (2, 5));
        assert_eq!(rows_frame(0, 0, Bd::UnPre, Bd::UnFol), (0, 0));
    }

    #[test]
    fn groups_offsets_move_by_peer_groups() {
        // Peer groups: [0,2) [2,3) [3,5).
        let peers = peers_of(&[1, 1, 2, 3, 3]);
        let expect = [(0, 2), (0, 2), (0, 3), (2, 5), (2, 5)];
        for (i, want) in expect.iter().enumerate() {
            let s = groups_pos(&Bd::Pre(Datum::Int8(1), TypeId::INT8), i, 5, &peers, true).expect("start");
            let e = groups_pos(&Bd::Cur, i, 5, &peers, false).expect("end");
            assert_eq!((s, e), *want, "row {i}");
        }
    }

    #[test]
    fn exclude_current_row_removes_only_self() {
        let peers = peers_of(&[1, 2, 3]);
        let f = frame_from_positions(2, 0, 3, FrameExclusion::CurrentRow, &peers);
        assert_eq!(f.excluded, vec![2]);
        assert_eq!(f.indexes().collect::<Vec<_>>(), vec![0, 1]);
    }

    #[test]
    fn exclude_ties_and_group() {
        let peers = peers_of(&[1, 1, 2]);
        let ties = frame_from_positions(0, 0, 3, FrameExclusion::Ties, &peers);
        assert_eq!(ties.indexes().collect::<Vec<_>>(), vec![0, 2]);
        let group = frame_from_positions(1, 0, 3, FrameExclusion::Group, &peers);
        assert_eq!(group.indexes().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn default_range_frame_includes_peers() {
        let peers = peers_of(&[1, 2, 2, 3]);
        let f = frame_from_positions(2, 0, peers.end(2), FrameExclusion::NoOthers, &peers);
        assert_eq!((f.start, f.end), (0, 3));
        assert!(f.excluded.is_empty());
    }

    #[test]
    fn empty_inverted_frame_is_empty() {
        let peers = peers_of(&[1, 2]);
        let f = frame_from_positions(0, 2, 1, FrameExclusion::NoOthers, &peers);
        assert!(f.is_empty());
        assert_eq!(f.start, f.end);
    }

    #[test]
    fn offsets_reject_null_and_negative() {
        let e = check_offset(&Datum::Null, false, true).expect_err("null");
        assert_eq!(e.sqlstate.code(), "22004");
        assert_eq!(e.message, "frame starting offset must not be null");
        let e = check_offset(&Datum::Int8(-1), false, false).expect_err("negative");
        assert_eq!(e.sqlstate.code(), "22013");
        assert_eq!(e.message, "frame ending offset must not be negative");
        assert!(check_offset(&Datum::Int8(0), false, true).is_ok());
        assert!(check_offset(&Datum::Int4(-2), true, true).is_ok(), "in_range refuses it");
    }

    #[test]
    fn partition_point_on_prefix() {
        assert_eq!(partition_point(5, |j| Ok(j < 3)).expect("pp"), 3);
        assert_eq!(partition_point(0, |_| Ok(true)).expect("pp"), 0);
        assert_eq!(partition_point(4, |_| Ok(false)).expect("pp"), 0);
    }

    fn test_ctx<'a>(session: &'a TestSession, io: &'a IoConfig, arg_types: &'a [TypeId]) -> FuncCtx<'a> {
        FuncCtx { env: builtin_env(), io, session, arg_types, result_type: TypeId::INT8, collation: 0 }
    }

    fn sum_int4(vals: &[i32], frames: &[WinFrame]) -> Vec<Option<i64>> {
        let session = TestSession::default();
        let io = IoConfig::default();
        let arg_types = [TypeId::INT4];
        let ctx = test_ctx(&session, &io, &arg_types);
        let spec = AggSpec {
            agg_oid: 2108,
            arg_types: vec![TypeId::INT4],
            result_type: TypeId::INT8,
            direct_args: Vec::new(),
            sort_orders: Vec::new(),
        };
        let v: Vec<Option<Vec<Datum>>> = vals.iter().map(|x| Some(vec![Datum::Int4(*x)])).collect();
        let out = agg_inner(&ctx, &spec, &v, frames).expect("sum over frames");
        out.iter().map(|d| d.as_i64()).collect()
    }

    #[test]
    fn running_sum_default_frame_with_peers() {
        // Values 1,2,2,3: RANGE UNBOUNDED PRECEDING .. CURRENT ROW gives equal sums for peers.
        let vals = [1, 2, 2, 3];
        let peers = peers_of(&vals);
        let frames: Vec<WinFrame> =
            (0..vals.len()).map(|i| frame_from_positions(i, 0, peers.end(i), FrameExclusion::NoOthers, &peers)).collect();
        assert_eq!(sum_int4(&vals, &frames), vec![Some(1), Some(5), Some(5), Some(8)]);
    }

    #[test]
    fn sliding_rows_sum() {
        let vals = [1, 2, 3, 4, 5];
        let frames: Vec<WinFrame> = (0..vals.len())
            .map(|i| {
                let (s, e) = rows_frame(
                    i,
                    vals.len(),
                    Bd::Pre(Datum::Int8(1), TypeId::INT8),
                    Bd::Fol(Datum::Int8(1), TypeId::INT8),
                );
                WinFrame { start: s, end: e, excluded: Vec::new() }
            })
            .collect();
        assert_eq!(sum_int4(&vals, &frames), vec![Some(3), Some(6), Some(9), Some(12), Some(9)]);
    }

    #[test]
    fn exclude_current_row_sum_uses_other_rows() {
        let vals = [1, 2, 3];
        let peers = peers_of(&vals);
        let frames: Vec<WinFrame> =
            (0..vals.len()).map(|i| frame_from_positions(i, 0, 3, FrameExclusion::CurrentRow, &peers)).collect();
        assert_eq!(sum_int4(&vals, &frames), vec![Some(5), Some(4), Some(3)]);
    }

    #[test]
    fn count_star_over_whole_partition() {
        let session = TestSession::default();
        let io = IoConfig::default();
        let arg_types: [TypeId; 0] = [];
        let ctx = test_ctx(&session, &io, &arg_types);
        let spec = AggSpec { agg_oid: 2803, arg_types: Vec::new(), result_type: TypeId::INT8, direct_args: Vec::new(), sort_orders: Vec::new() };
        let vals: Vec<Option<Vec<Datum>>> = vec![Some(Vec::new()); 3];
        let frames: Vec<WinFrame> = (0..3).map(|_| WinFrame { start: 0, end: 3, excluded: Vec::new() }).collect();
        let out = agg_inner(&ctx, &spec, &vals, &frames).expect("count");
        assert_eq!(out.iter().map(|d| d.as_i64()).collect::<Vec<_>>(), vec![Some(3), Some(3), Some(3)]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod spill_tests {
        use super::*;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        use pgarbor_plan::plan::SortKeySpec;
        use pgarbor_sql::ir::BoundExpr;
        use pgarbor_types::oids;

        use crate::context::{EngineServices, ExecContext, GucAccess, SessionEnv};
        use crate::memtxn::MemTxn;
        use crate::runtime::Runtime;

        struct VecSource {
            orig: Vec<Row>,
            rows: VecDeque<Row>,
        }

        impl RowSource for VecSource {
            fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
                Ok(self.rows.pop_front())
            }
            fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
                self.rows = self.orig.iter().cloned().collect();
                Ok(())
            }
        }

        struct SpillGuc {
            work_mem: &'static str,
            temp_file_limit: &'static str,
            log_temp_files: &'static str,
        }

        impl GucAccess for SpillGuc {
            fn get(&self, name: &str) -> Option<String> {
                match name.to_ascii_lowercase().as_str() {
                    "work_mem" => Some(self.work_mem.to_string()),
                    "temp_file_limit" => Some(self.temp_file_limit.to_string()),
                    "log_temp_files" => Some(self.log_temp_files.to_string()),
                    _ => None,
                }
            }
            fn set(&self, name: &str, _value: &str, _is_local: bool) -> Result<String> {
                Err(PgError::internal(format!("unexpected set({name})")))
            }
            fn check_reset(&self, _name: &str) -> Result<()> {
                Ok(())
            }
            fn check_parameter_name(&self, _name: &str) -> Result<()> {
                Ok(())
            }
            fn check_setting(&self, _name: &str, _value: &str) -> Result<()> {
                Ok(())
            }
            fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
                Ok(Vec::new())
            }
        }

        struct LogCapture(Rc<RefCell<Vec<String>>>);

        impl EngineServices for LogCapture {
            fn server_log(&self, message: &str) {
                self.0.borrow_mut().push(message.to_string());
            }
        }

        fn sample_rows(n: usize) -> Vec<Row> {
            (0..n)
                .map(|i| {
                    let part = (i / (n / 2).max(1)) as i32;
                    vec![
                        Datum::Int4(part),
                        Datum::Int4(i as i32),
                        Datum::Text(format!("{i:04}-{}", "p".repeat(120))),
                    ]
                })
                .collect()
        }

        fn make_window_op(rows: Vec<Row>) -> WindowAggOp {
            let part_col = BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::INT4, collation: 0 };
            let ord_col = BoundExpr { kind: ExprKind::InputRef(1), ty: TypeId::INT4, collation: 0 };
            let ord_spec = SortKeySpec { expr: ord_col.clone(), descending: false, nulls_first: false, using_op: None, collation: 0 };
            let spec = WinSpec {
                partition_by: vec![part_col],
                part_types: vec![(TypeId::INT4, 0)],
                order_keys: vec![SortKeyRt::from_spec(&ord_spec)],
                frame: FrameSpec {
                    units: FrameUnits::Range,
                    start: FrameBound::UnboundedPreceding,
                    end: FrameBound::CurrentRow,
                    exclusion: FrameExclusion::NoOthers,
                    is_default: true,
                    between: false,
                },
                funcs: vec![
                    WindowCall {
                        func: 3100,
                        name: "row_number".to_string(),
                        args: Vec::new(),
                        arg_types: Vec::new(),
                        star: false,
                        filter: None,
                        result_type: TypeId::INT8,
                        is_agg: false,
                        ignore_nulls: false,
                    },
                    WindowCall {
                        func: 2108,
                        name: "sum".to_string(),
                        args: vec![ord_col],
                        arg_types: vec![TypeId { oid: oids::INT4, typmod: -1 }],
                        star: false,
                        filter: None,
                        result_type: TypeId::INT8,
                        is_agg: true,
                        ignore_nulls: false,
                    },
                ],
            };
            WindowAggOp {
                spec,
                input: Box::new(VecSource { orig: rows.clone(), rows: rows.into() }),
                bounds: None,
                pending: None,
                input_done: false,
                done: false,
                out: VecDeque::new(),
                out_spilled: None,
                spill_disk: SpillDiskUsage::new(),
                store: None,
                gate: Gate { run_condition: None, filter: None, top: false, status: Status::Run },
                stream: None,
            }
        }

        fn run_with_guc<T>(
            guc: &SpillGuc,
            logs: Rc<RefCell<Vec<String>>>,
            f: impl FnOnce(&mut Executor) -> Result<T>,
        ) -> Result<T> {
            let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
            let services = LogCapture(logs);
            let rng = Cell::new(1u128);
            let mut txn = MemTxn::new();
            let se = SessionEnv::new(env, IoConfig::default(), guc, &services, &rng, 0, 0);
            let mut cx = ExecContext::new(&mut txn, se);
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, &mut cx);
            f(&mut ex)
        }

        #[test]
        fn spilled_partition_matches_in_memory_and_logs_temp_files() -> Result<()> {
            let rows = sample_rows(900);
            let in_mem_guc = SpillGuc { work_mem: "16MB", temp_file_limit: "-1", log_temp_files: "-1" };
            let in_mem = run_with_guc(&in_mem_guc, Rc::new(RefCell::new(Vec::new())), |ex| {
                let mut op = make_window_op(rows.clone());
                let mut out = Vec::new();
                while let Some(r) = op.next(ex)? {
                    out.push(r);
                }
                assert!(!op.spill_disk.used_disk());
                Ok(out)
            })?;

            let before = pgarbor_common::iocounts::current();
            let logs = Rc::new(RefCell::new(Vec::new()));
            let spill_guc = SpillGuc { work_mem: "64kB", temp_file_limit: "-1", log_temp_files: "0" };
            let spilled = run_with_guc(&spill_guc, Rc::clone(&logs), |ex| {
                let mut op = make_window_op(rows.clone());
                let mut out = Vec::new();
                while let Some(r) = op.next(ex)? {
                    out.push(r);
                }
                assert!(op.spill_disk.used_disk());
                assert_eq!(op.spill_disk.current_bytes(), 0);
                assert!(op.spill_disk.peak_bytes() > 64 * 1024);
                Ok(out)
            })?;
            let after = pgarbor_common::iocounts::current();

            assert_eq!(spilled, in_mem);
            assert!(after.temp_files > before.temp_files);
            assert!(after.temp_bytes > before.temp_bytes);
            assert!(!logs.borrow().is_empty());
            assert!(logs.borrow().iter().all(|l| l.starts_with("LOG:  temporary file: path \"pg_temp/spill-")));
            Ok(())
        }

        #[test]
        fn spilled_partition_enforces_temp_file_limit() -> Result<()> {
            let rows = sample_rows(900);
            let logs = Rc::new(RefCell::new(Vec::new()));
            let limit_guc = SpillGuc { work_mem: "64kB", temp_file_limit: "10kB", log_temp_files: "-1" };
            let err = run_with_guc(&limit_guc, logs, |ex| {
                let mut op = make_window_op(rows);
                while let Some(_) = op.next(ex)? {}
                Ok(())
            })
            .expect_err("temp_file_limit must reject spilled window partition");
            assert_eq!(err.sqlstate.code(), "53400");
            assert_eq!(err.message, "temporary file size exceeds temp_file_limit (10kB)");
            Ok(())
        }
    }
