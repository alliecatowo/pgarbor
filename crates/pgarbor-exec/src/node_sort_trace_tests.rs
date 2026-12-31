//! `trace_sort` unit tests, split from `node_sort.rs`.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use pgarbor_catalog::session::SettingRow;
use pgarbor_plan::plan::SortKeySpec;
use pgarbor_types::context::IoConfig;

use super::*;
use crate::context::{EngineServices, ExecContext, GucAccess, NoGuc, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

struct TraceGuc(&'static [(&'static str, &'static str)]);

impl GucAccess for TraceGuc {
    fn get(&self, name: &str) -> Option<String> {
        self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| (*v).to_string())
    }
    fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
        NoGuc.set(name, value, is_local)
    }
    fn check_setting(&self, name: &str, value: &str) -> Result<()> {
        NoGuc.check_setting(name, value)
    }
    fn check_reset(&self, name: &str) -> Result<()> {
        NoGuc.check_reset(name)
    }
    fn check_parameter_name(&self, name: &str) -> Result<()> {
        NoGuc.check_parameter_name(name)
    }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        NoGuc.settings()
    }
}

struct LogCapture(Rc<RefCell<Vec<String>>>);

impl EngineServices for LogCapture {
    fn server_log(&self, message: &str) {
        self.0.borrow_mut().push(message.to_string());
    }
}

struct VecInput(VecDeque<Row>);

impl RowSource for VecInput {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        Ok(self.0.pop_front())
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        Ok(())
    }
}

fn run_sort_with_guc(guc_pairs: &'static [(&'static str, &'static str)], input: Vec<Row>, limit: Option<usize>) -> Vec<String> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let guc = TraceGuc(guc_pairs);
    let logs = Rc::new(RefCell::new(Vec::new()));
    let services = LogCapture(Rc::clone(&logs));
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    let key_spec = SortKeySpec {
        expr: BoundExpr::input_ref(0, TypeId::INT8),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    };
    let mut op = SortOp {
        locks: Vec::new(),
        current: None,
        input: Box::new(VecInput(VecDeque::from(input))),
        keys: vec![SortKeyRt::from_spec(&key_spec)],
        limit,
        rows: Vec::new(),
        spilled: None,
        spill_disk: SpillDiskUsage::new(),
        rewinds: false,
        scrollable: false,
        walk: Walk::default(),
        filled: false,
        filled_epoch: 0,
        filled_no_params: true,
        cur_no_params: true,
        ticks: 0,
        measured: None,
        report: None,
    };
    while op.next(&mut ex).unwrap().is_some() {}
    logs.borrow().clone()
}

#[test]
fn trace_sort_silent_when_off() {
    let rows = vec![vec![Datum::Int8(3)], vec![Datum::Int8(1)], vec![Datum::Int8(2)]];
    assert!(run_sort_with_guc(&[], rows.clone(), None).is_empty());
    assert!(run_sort_with_guc(&[("trace_sort", "off")], rows, None).is_empty());
}

#[test]
fn trace_sort_logs_in_memory_and_top_n() {
    let rows = vec![vec![Datum::Int8(3)], vec![Datum::Int8(1)], vec![Datum::Int8(2)]];
    let logs = run_sort_with_guc(&[("trace_sort", "on")], rows.clone(), None);
    assert_eq!(logs.len(), 2);
    assert!(logs[0].starts_with("LOG:  begin tuple sort: nkeys = 1, workMem = "));
    assert!(logs[0].ends_with(", randomAccess = f"));
    assert!(logs[1].starts_with("LOG:  quicksort ended, Memory: "));

    let top_logs = run_sort_with_guc(&[("trace_sort", "on")], rows, Some(2));
    assert_eq!(top_logs.len(), 2);
    assert!(top_logs[1].starts_with("LOG:  top-N heapsort ended, Memory: "));
}

#[test]
fn trace_sort_empty_measured_never_logs_in_progress() {
    assert_eq!(sort_method_name(SortMethod::InProgress), "quicksort");
    let logs = run_sort_with_guc(&[("trace_sort", "on")], Vec::new(), None);
    assert_eq!(logs.len(), 2);
    assert!(!logs.iter().any(|l| l.contains("still in progress")), "{logs:?}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn trace_sort_logs_external_sort_runs() {
    let rows: Vec<Row> = (1..=2500i64)
        .map(|i| vec![Datum::Int8((i * 7919) % 2500), Datum::Text("zzzzzzzzzzzzzzzzzzzz".to_string())])
        .collect();
    let logs = run_sort_with_guc(&[("trace_sort", "on"), ("work_mem", "64kB")], rows, None);
    assert!(logs.iter().any(|l| l.starts_with("LOG:  begin tuple sort: nkeys = 1, workMem = 64, randomAccess = f")));
    assert!(logs.iter().any(|l| l.starts_with("LOG:  switching to external sort with ") && l.contains(" tapes: ")));
    assert!(logs.iter().any(|l| l.starts_with("LOG:  external merge ended, Disk: ")));
}
