use super::{settings, worker_session_options};
use crate::{Database, OpenOptions};

#[test]
fn settings_parse_autovacuum_work_mem_and_worker_slots_bound() {
    let db = Database::create("memory.pga", OpenOptions::in_memory()).expect("db");
    let defaults = settings(&db).expect("default settings");
    assert_eq!(defaults.work_mem_kb, -1);
    assert!(defaults.max_workers >= 1);

    let bounded = Database::create(
        "memory.pga",
        OpenOptions {
            settings: vec![
                ("autovacuum_max_workers".into(), "8".into()),
                ("autovacuum_worker_slots".into(), "2".into()),
                ("autovacuum_work_mem".into(), "16MB".into()),
            ],
            ..OpenOptions::in_memory()
        },
    )
    .expect("bounded db");
    let s = settings(&bounded).expect("bounded settings");
    assert_eq!(s.max_workers, 2);
    assert_eq!(s.work_mem_kb, 16 * 1024);

    let wide = Database::create(
        "memory.pga",
        OpenOptions {
            settings: vec![
                ("autovacuum_max_workers".into(), "3".into()),
                ("autovacuum_worker_slots".into(), "16".into()),
                ("autovacuum_work_mem".into(), "-1".into()),
            ],
            ..OpenOptions::in_memory()
        },
    )
    .expect("wide db");
    let s = settings(&wide).expect("wide settings");
    assert_eq!(s.max_workers, 3);
    assert_eq!(s.work_mem_kb, -1);
}

#[test]
fn worker_session_options_injects_maintenance_work_mem_only_when_positive() {
    let inherit = worker_session_options("postgres", -1);
    assert!(!inherit.startup_gucs.iter().any(|(k, _)| k == "maintenance_work_mem"));

    let zero = worker_session_options("postgres", 0);
    assert!(!zero.startup_gucs.iter().any(|(k, _)| k == "maintenance_work_mem"));

    let custom = worker_session_options("postgres", 4096);
    assert!(custom
        .startup_gucs
        .iter()
        .any(|(k, v)| k == "maintenance_work_mem" && v == "4096kB"));
}
