//! Unit tests for `node_gather`.
use super::*;
use std::collections::HashSet;
use pgarbor_plan::explain_fmt::ScanCounters;
use pgarbor_plan::plan::{AggSplit, NodeKind};
use pgarbor_plan::plan::{AggStrategy, AggregateNode, AppendNode, SeqScan, TableRef};

fn seq_scan_node(oid: Oid, name: &str) -> PlanNode {
    PlanNode::new(
        NodeKind::SeqScan(SeqScan {
            table: TableRef {
                oid,
                schema: "public".into(),
                name: name.into(),
                alias: name.into(),
                ncols: 0,
                col_types: Vec::new(),
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
            },
            filter: None,
            with_rowid: false,
            needed: Vec::new(),
            sample: None,
            tid: None,
            system: Vec::new(),
        }),
        Vec::new(),
    )
}

#[test]
fn collect_parallel_appends_excludes_nonpartial_and_serial_scans() {
    let s_whole = seq_scan_node(1, "p1");
    let whole_agg = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            split: AggSplit::Simple,
            strategy: AggStrategy::Sorted,
            input: s_whole,
            group_keys: Vec::new(),
            aggs: Vec::new(),
            grouping_sets: None,
            expected_groups: Vec::new(),
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            having: None,
        })),
        Vec::new(),
    );
    let s_serial = seq_scan_node(2, "p2");
    let s_partial = seq_scan_node(3, "p3");
    let partial_agg = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            split: AggSplit::Partial,
            strategy: AggStrategy::Hashed,
            input: s_partial,
            group_keys: Vec::new(),
            aggs: Vec::new(),
            grouping_sets: None,
            expected_groups: Vec::new(),
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            having: None,
        })),
        Vec::new(),
    );
    let append = PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![whole_agg, s_serial, partial_agg],
            ..AppendNode::default()
        }),
        Vec::new(),
    );
    let mut driving = Vec::new();
    append.driving_scans(&mut driving);
    assert_eq!(driving.len(), 3);
    let mut serial_ptrs = HashSet::new();
    serial_ptrs.insert(std::ptr::from_ref(driving[1]) as usize);
    let mut appends = Vec::new();
    let mut excluded = HashSet::new();
    collect_parallel_appends(&append, &serial_ptrs, &mut appends, &mut excluded);
    assert_eq!(appends.len(), 1);
    assert_eq!(appends[0].1.nonpartial, vec![0, 1]);
    assert_eq!(appends[0].1.partial, vec![2]);
    assert!(excluded.contains(&(std::ptr::from_ref(driving[0]) as usize)));
    assert!(excluded.contains(&(std::ptr::from_ref(driving[1]) as usize)));
    assert!(!excluded.contains(&(std::ptr::from_ref(driving[2]) as usize)));
}

#[test]
fn add_actual_preserves_leader_and_per_worker_sort_reports() {
    use pgarbor_plan::explain_fmt::{SortMethod, SortReport, Space};

    let report = |method, kilobytes| SortReport { method, space: Space { disk: false, kilobytes } };
    let node = |sort| NodeActual {
        rows: 100.0,
        loops: 1,
        scan: ScanCounters { sort: Some(sort), ..ScanCounters::default() },
        ..NodeActual::default()
    };
    let mut total = NodeActual::default();
    add_actual(&mut total, &node(report(SortMethod::Quicksort, 50)), Some(2));
    add_actual(&mut total, &node(report(SortMethod::Quicksort, 60)), None);
    add_actual(&mut total, &node(report(SortMethod::Quicksort, 45)), Some(0));
    add_actual(&mut total, &node(report(SortMethod::InProgress, 0)), Some(1));
    add_actual(&mut total, &node(report(SortMethod::Quicksort, 55)), Some(1));
    // Second loop updates worker 0 without duplicating or dropping worker 1/2 or leader.
    add_actual(&mut total, &node(report(SortMethod::Quicksort, 48)), Some(0));
    add_actual(&mut total, &node(report(SortMethod::InProgress, 0)), Some(2));

    assert_eq!(total.scan.sort, Some(report(SortMethod::Quicksort, 60)));
    assert_eq!(
        total.scan.worker_sorts,
        vec![
            (0, report(SortMethod::Quicksort, 48)),
            (1, report(SortMethod::Quicksort, 55)),
            (2, report(SortMethod::Quicksort, 50)),
        ]
    );
}

#[test]
fn driving_scans_and_parallel_hash_joins_traverse_distinct() {
    use pgarbor_plan::plan::{DistinctNode, DistinctStrategy, HashJoinNode, JoinType};

    let outer = seq_scan_node(1, "t1");
    let inner = seq_scan_node(2, "t2");
    let hj = PlanNode::new(
        NodeKind::HashJoin(Box::new(HashJoinNode {
            inner_unique: false,
            join_type: JoinType::Inner,
            outer,
            inner,
            outer_keys: Vec::new(),
            inner_keys: Vec::new(),
            eq_ops: Vec::new(),
            qual: None,
            parallel: true,
        })),
        Vec::new(),
    );
    let distinct = PlanNode::new(
        NodeKind::Distinct(Box::new(DistinctNode {
            strategy: DistinctStrategy::Hashed,
            input: hj,
            key_slots: vec![0],
            collations: vec![0],
        })),
        Vec::new(),
    );

    let mut driving = Vec::new();
    distinct.driving_scans(&mut driving);
    assert_eq!(driving.len(), 2);

    let mut hashes = Vec::new();
    parallel_hash_joins(&distinct, &mut hashes);
    assert_eq!(hashes.len(), 1);
}

#[test]
fn worker_guc_settings_applies_overrides_and_reflects_mutations() -> Result<()> {
    let rows = vec![
        SettingRow {
            name: "max_parallel_workers_per_gather".into(),
            setting: Some("0".into()),
            ..SettingRow::default()
        },
        SettingRow {
            name: "debug_parallel_query".into(),
            setting: Some("off".into()),
            ..SettingRow::default()
        },
        SettingRow {
            name: "work_mem".into(),
            setting: Some("4096".into()),
            ..SettingRow::default()
        },
        SettingRow {
            name: "archive_command".into(),
            setting: Some("(disabled)".into()),
            ..SettingRow::default()
        },
    ];
    let mut values = HashMap::new();
    values.insert("max_parallel_workers_per_gather".into(), "0".into());
    values.insert("debug_parallel_query".into(), "off".into());
    values.insert("work_mem".into(), "4MB".into());
    values.insert("archive_command".into(), String::new());
    let guc = WorkerGuc {
        values: RefCell::new(values),
        saved: RefCell::default(),
        mutated: RefCell::default(),
        saved_mutated: RefCell::default(),
        setting_rows: &rows,
    };

    let lookup = |rows: &[SettingRow], name: &str| {
        rows.iter().find(|r| r.name == name).and_then(|r| r.setting.as_deref()).map(str::to_string)
    };
    let initial = guc.settings()?;
    assert_eq!(lookup(&initial, "max_parallel_workers_per_gather").as_deref(), Some("0"));
    assert_eq!(lookup(&initial, "debug_parallel_query").as_deref(), Some("off"));
    assert_eq!(lookup(&initial, "work_mem").as_deref(), Some("4096"));
    assert_eq!(lookup(&initial, "archive_command").as_deref(), Some("(disabled)"));

    guc.push_nest()?;
    guc.set("WORK_MEM", "16MB", true)?;
    let updated = guc.settings()?;
    assert_eq!(lookup(&updated, "work_mem").as_deref(), Some("16MB"));
    assert_eq!(lookup(&updated, "archive_command").as_deref(), Some("(disabled)"));
    assert_eq!(lookup(&updated, "max_parallel_workers_per_gather").as_deref(), Some("0"));
    assert_eq!(lookup(&updated, "debug_parallel_query").as_deref(), Some("off"));

    guc.pop_nest()?;
    let reverted = guc.settings()?;
    assert_eq!(lookup(&reverted, "work_mem").as_deref(), Some("4096"));
    Ok(())
}
