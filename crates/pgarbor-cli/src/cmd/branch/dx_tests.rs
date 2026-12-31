use super::*;
use pgarbor_branches::compare::{CompareSide, DatabaseCompareDiff, SpaceDiff, SpaceKind};
use pgarbor_common::{CommitSeq, PageId};

#[test]
fn renders_multidb_markdown_summary() {
    let report = CompareReport {
        a: CompareSide { id: BranchId([1; 16]), name: "main".into(), root: PageId(1), head_seq: CommitSeq(1) },
        b: CompareSide { id: BranchId([2; 16]), name: "feat".into(), root: PageId(2), head_seq: CommitSeq(2) },
        same_root: false,
        identical: false,
        spaces: vec![SpaceDiff { space: SpaceKind::Relation(16384), only_in_a: 0, only_in_b: 2, changed: 1, samples: vec![] }],
        truncated: false,
        a_is_parent_of_b: true,
        b_is_parent_of_a: false,
        shared_pages: Some(10),
        exclusive_pages_a: Some(1),
        exclusive_pages_b: Some(3),
        extra_databases: vec![DatabaseCompareDiff {
            db_oid: 16384,
            root_a: PageId(3),
            root_b: PageId(4),
            same_root: false,
            identical: false,
            spaces: vec![SpaceDiff { space: SpaceKind::Catalog, only_in_a: 0, only_in_b: 1, changed: 0, samples: vec![] }],
            truncated: false,
        }],
    };
    let md = render_compare_markdown(&report);
    assert!(md.contains("Database `postgres` (oid 5)"));
    assert!(md.contains("Database oid 16384"));
}

#[test]
fn sanitizes_git_branch_names_and_rejects_detached_head() {
    assert_eq!(sanitize_git_branch("git/", "feat/login").unwrap(), "git/feat/login");
    assert_eq!(sanitize_git_branch("git/", "feature login@v2").unwrap(), "git/feature-login-v2");
    assert_eq!(sanitize_git_branch("work/", "/a//b/").unwrap(), "work/a/b");
    assert_eq!(sanitize_git_branch("", "main").unwrap(), "main");
    assert_eq!(sanitize_git_branch("/-bad/", "fix").unwrap(), "bad/fix");
    let long = "a".repeat(250);
    assert_eq!(sanitize_git_branch("git/", &long).unwrap().len(), 200);
    assert!(sanitize_git_branch("git/", "HEAD").is_err());
    assert!(sanitize_git_branch("git/", "").is_err());
    assert!(sanitize_git_branch("git/", "///---").is_err());
}

#[test]
fn for_git_routes_through_control_socket_when_served() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("served.pga");
    let db = pgarbor::Database::create(&path, pgarbor::OpenOptions::default()).expect("create");
    let main = db.list_branches(false).expect("branches").remove(0);
    let info = crate::reports::ServeInfo {
        format: crate::serve_registry::INFO_FORMAT.into(),
        pid: std::process::id(),
        db_path: std::fs::canonicalize(&path).expect("canon").display().to_string(),
        db_uuid: db.engine().container().db_uuid().to_hyphenated(),
        started_unix_ms: 0,
        listeners: vec![crate::reports::ListenerInfo {
            branch: main.name.clone(),
            branch_id: Some(main.id.clone()),
            host: "127.0.0.1".into(),
            port: 5432,
            socket_dir: None,
            on_demand: false,
        }],
        control: None,
        branch_routing: true,
        auto_branch: false,
    };
    crate::serve_registry::write_info(&path, &info).expect("write info");
    let control = crate::control::ControlServer::start(
        db.clone(),
        crate::control::ControlConfig {
            db_path: path.clone(),
            primary_branch: main.name.clone(),
            primary_branch_id: BranchId::parse(&main.id).expect("id"),
            primary_host: "127.0.0.1".into(),
            primary_port: 5432,
            template: pgarbor_wire::ServerConfig::loopback("main"),
        },
    )
    .expect("start control");

    let args = BranchForGitArgs {
        from: None,
        prefix: "git/".into(),
        create: true,
        git_branch: Some("feat/served-create".into()),
        db: DbFlag { db: Some(path.clone()) },
    };
    let out = CaptureBuf::default();
    let err = CaptureBuf::default();
    let mut ctx = Ctx::with_sinks(true, Box::new(out.clone()), Box::new(err));
    let exit = for_git(&mut ctx, &args).expect("for_git via control socket");
    assert_eq!(exit, Exit::OK);
    let json: serde_json::Value =
        serde_json::from_slice(&out.0.lock().expect("lock")).expect("json output");
    assert_eq!(json["branch"], "git/feat/served-create");
    assert_eq!(json["created"], true);
    assert_eq!(json["exists"], true);
    assert!(db.list_branches(false).expect("list").iter().any(|b| b.name == "git/feat/served-create"));

    // Running again sees the existing branch without failing.
    let out2 = CaptureBuf::default();
    let mut ctx2 = Ctx::with_sinks(true, Box::new(out2.clone()), Box::new(CaptureBuf::default()));
    for_git(&mut ctx2, &args).expect("second for_git");
    let json2: serde_json::Value =
        serde_json::from_slice(&out2.0.lock().expect("lock")).expect("json2");
    assert_eq!(json2["created"], false);
    assert_eq!(json2["exists"], true);

    control.stop().expect("stop control");
    let _ = crate::serve_registry::remove_info(&path);
    db.close().expect("close");
}

#[test]
fn rewind_requires_confirm_and_preserves_undo_branch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("rewind.pga");
    let db = Database::create(&path, pgarbor::OpenOptions::default()).expect("create");
    {
        let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE items (id int primary key, v text)").expect("create t");
        s.simple_query("INSERT INTO items VALUES (1, 'v1')").expect("insert 1");
    }
    let mgr = db.engine().branches();
    let rec1 = mgr.get(&BranchRef::name("main")).expect("get main 1");
    let lsn1 = AtTarget::format_lsn(pgarbor_branches::history::commit_seq_to_lsn(rec1.head_seq));
    mgr.record_history_point(
        &BranchRef::Id(rec1.id),
        pgarbor_branches::manager::HistoryPoint {
            commit_seq: rec1.head_seq,
            lsn: pgarbor_branches::history::commit_seq_to_lsn(rec1.head_seq),
            time_unix_us: 1_000_000,
            data_root: rec1.data_root,
            extra_databases: Vec::new(),
            kind: "commit".to_string(),
        },
    )
    .expect("record 1");
    {
        let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
        s.simple_query("INSERT INTO items VALUES (2, 'v2')").expect("insert 2");
    }
    // Unprotect main so rewind can reset it.
    mgr.set_protected(&BranchRef::name("main"), false).expect("unprotect");
    db.close().expect("close");
    drop(db);

    let unconfirmed = RewindArgs {
        file: Some(path.clone()),
        to: lsn1.clone(),
        branch: None,
        confirm: false,
        undo_name: Some("before-rewind".to_string()),
        db: DbFlag::default(),
    };
    let mut ctx = Ctx::with_sinks(true, Box::new(CaptureBuf::default()), Box::new(CaptureBuf::default()));
    let err = rewind(&mut ctx, &unconfirmed).expect_err("must require --confirm");
    assert_eq!(err.exit, Exit::REFUSED);

    let confirmed = RewindArgs { confirm: true, ..unconfirmed };
    let out = CaptureBuf::default();
    let mut ctx = Ctx::with_sinks(true, Box::new(out.clone()), Box::new(CaptureBuf::default()));
    let exit = rewind(&mut ctx, &confirmed).expect("rewind ok");
    assert_eq!(exit, Exit::OK);
    let json: serde_json::Value =
        serde_json::from_slice(&out.0.lock().expect("lock")).expect("json");
    assert_eq!(json["branch"], "main");
    assert_eq!(json["undo_branch"], "before-rewind");

    let db2 = Database::open(&path, pgarbor::OpenOptions::default()).expect("reopen");
    let mut s_main = db2.session("main", pgarbor::SessionOptions::default()).expect("s_main");
    let r_main = s_main.simple_query("SELECT count(*) FROM items").expect("count main");
    let mut s_undo = db2.session("before-rewind", pgarbor::SessionOptions::default()).expect("s_undo");
    let r_undo = s_undo.simple_query("SELECT count(*) FROM items").expect("count undo");
    let count_of = |res: Vec<pgarbor::StatementOutput>| -> String {
        match &res[0].result {
            pgarbor::StatementResult::Rows { rows, .. } => format!("{:?}", rows[0][0]),
            other => panic!("expected rows, got {other:?}"),
        }
    };
    assert_eq!(count_of(r_main), "Int8(1)");
    assert_eq!(count_of(r_undo), "Int8(2)");
    drop(s_main);
    drop(s_undo);
    db2.close().expect("close");
}
