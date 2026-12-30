use super::*;

#[test]
fn hazard_scanner_catches_all_rules_and_ignores_comments_and_strings() {
    let sql = "
        -- DROP TABLE ignored_comment;
        /* TRUNCATE ignored_block; /* nested VACUUM FULL ignored; */ still ignored */
        INSERT INTO notes VALUES ('DROP TABLE ignored_str; ALTER TABLE x DROP COLUMN y');
        INSERT INTO notes VALUES ($$CLUSTER ignored_dollar;$$);
        INSERT INTO notes VALUES (E'it\\'s; DROP TABLE ignored_esc');
        CREATE TABLE t (\"drop\" int);
        DROP TABLE old_users;
        TRUNCATE sessions;
        ALTER TABLE users DROP COLUMN legacy_email;
        ALTER TABLE users DROP IF EXISTS old_flag;
        ALTER TABLE users DROP CONSTRAINT u_chk;
        ALTER TABLE users ALTER COLUMN age TYPE bigint;
        ALTER TABLE users ADD COLUMN role text NOT NULL;
        ALTER TABLE users ADD COLUMN status text NOT NULL DEFAULT 'active';
        ALTER TABLE users ADD COLUMN checked int CHECK (checked IS NOT NULL);
        ALTER TABLE users ALTER COLUMN bio SET NOT NULL;
        CREATE INDEX idx_users_name ON users (name);
        CREATE UNIQUE INDEX CONCURRENTLY idx_users_email ON users (email);
        ALTER TABLE orders ADD CONSTRAINT fk_user FOREIGN KEY (user_id) REFERENCES users (id);
        ALTER TABLE orders ADD CONSTRAINT fk_org FOREIGN KEY (org_id) REFERENCES orgs (id) NOT VALID;
        VACUUM FULL users;
        VACUUM (ANALYZE, FULL) users;
        VACUUM (FULL FALSE) users;
        CLUSTER users USING idx_users_name;
    ";
    let rules: Vec<(&str, &str)> = analyze_migration_hazards(sql)
        .into_iter()
        .map(|h| (h.rule, h.severity))
        .collect();
    assert_eq!(
        rules,
        vec![
            ("drop_table", "high"),
            ("truncate", "high"),
            ("drop_column", "high"),
            ("drop_column", "high"),
            ("alter_column_type", "high"),
            ("add_column_not_null_no_default", "high"),
            ("set_not_null", "medium"),
            ("create_index_non_concurrent", "medium"),
            ("add_foreign_key_without_not_valid", "medium"),
            ("vacuum_full", "high"),
            ("vacuum_full", "high"),
            ("cluster", "high"),
        ]
    );
}

#[test]
fn hazard_scanner_splits_multi_action_alter_table() {
    let sql = "alter table items add column a int not null, alter column b set data type text, drop column c;";
    let rules: Vec<&str> = analyze_migration_hazards(sql).into_iter().map(|h| h.rule).collect();
    assert_eq!(rules, vec!["add_column_not_null_no_default", "alter_column_type", "drop_column"]);
}

#[test]
fn hazard_scanner_catches_extra_ddl_and_vacuum_bool_variants() {
    let sql = "
        DROP SCHEMA legacy CASCADE;
        DROP SCHEMA empty_only;
        DROP INDEX idx_old;
        DROP INDEX CONCURRENTLY idx_safe;
        ALTER TABLE orders ADD COLUMN buyer_id int REFERENCES users(id);
        ALTER TABLE orders ADD COLUMN total_cents int GENERATED ALWAYS AS (qty * price) STORED;
        VACUUM (FULL 0) users;
        VACUUM (FULL 'false') users;
        VACUUM (FULL 'on') users;
    ";
    let rules: Vec<(&str, &str)> = analyze_migration_hazards(sql)
        .into_iter()
        .map(|h| (h.rule, h.severity))
        .collect();
    assert_eq!(
        rules,
        vec![
            ("drop_schema_cascade", "high"),
            ("drop_index_non_concurrent", "medium"),
            ("add_column_references", "medium"),
            ("add_column_generated_stored", "high"),
            ("vacuum_full", "high"),
        ]
    );
}

#[test]
fn unique_scratch_names_never_collide() {
    let a = unique_scratch_name();
    let b = unique_scratch_name();
    assert_ne!(a, b);
}

#[test]
fn extract_dml_tables_finds_data_only_targets() {
    let sql = "DELETE FROM users WHERE id = 1; UPDATE app.orders SET x = 1; INSERT INTO events VALUES (1); TRUNCATE TABLE sessions;";
    let found: Vec<String> = extract_dml_tables(sql).into_iter().collect();
    assert_eq!(found, vec!["app.orders", "public.events", "public.sessions", "public.users"]);
}

#[test]
fn plan_parser_and_regression_detection() {
    let a_lines = vec![
        "Index Scan using users_pkey on users  (cost=0.15..8.17 rows=1 width=36) (actual time=0.012..0.015 rows=1 loops=1)".to_string(),
        "  Index Cond: (id = 42)".to_string(),
        "Execution Time: 0.040 ms".to_string(),
    ];
    let b_lines = vec![
        "Seq Scan on users  (cost=0.00..25.00 rows=1 width=36) (actual time=0.100..0.120 rows=1 loops=1)".to_string(),
        "  Filter: (id = 42)".to_string(),
        "Execution Time: 0.250 ms".to_string(),
    ];
    let pa = parse_plan_text(&a_lines);
    let pb = parse_plan_text(&b_lines);
    assert_eq!(pa.operators, vec!["Index Scan"]);
    assert_eq!(pa.total_cost, Some(8.17));
    assert_eq!(pa.execution_time_ms, Some(0.040));
    assert_eq!(pb.operators, vec!["Seq Scan"]);
    assert_eq!(pb.total_cost, Some(25.0));
    assert_eq!(pb.execution_time_ms, Some(0.250));

    let entry = compare_plans("SELECT * FROM users WHERE id = 42", Some(pa), None, Some(pb), None, true);
    assert!(entry.shape_changed);
    assert!(entry.regressed);
    assert!(entry.cost_ratio.is_some_and(|r| r > 3.0));
    assert!(entry.time_ratio.is_some_and(|r| r > 6.0));
    assert!(entry.flags.iter().any(|f| f.contains("scan regression")));
}
