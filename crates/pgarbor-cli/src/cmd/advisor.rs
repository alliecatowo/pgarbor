//! `pgarbor advisor [FILE]`: read-only database health and performance advisor emitting runnable
//! SQL recommendations for missing primary keys, high sequential scans, unused/duplicate indexes,
//! slow `pg_stat_statements` queries, and container bloat.
use std::collections::{BTreeMap, BTreeSet};

use pgarbor::{Session, SessionOptions};
use pgarbor_branches::BranchManager;
use pgarbor_storage::VerifyLevel;
use serde::Serialize;

use crate::cli::{AdvisorArgs, TargetFlags};
use crate::cmd::dump::quote_ident;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::humanize;
use crate::open::{open_container_readonly, open_database, OpenSpec};
use crate::paths::{bind_branch, resolve_target};

#[derive(Debug, Clone, Serialize)]
struct AdvisorFinding {
    category: &'static str,
    severity: &'static str,
    object: String,
    message: String,
    recommendation_sql: String,
}

#[derive(Debug, Clone, Serialize)]
struct SlowQueryEntry {
    query: String,
    calls: i64,
    total_exec_time_ms: f64,
    mean_exec_time_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
struct BloatSummary {
    file_bytes: u64,
    reachable_bytes: u64,
    garbage_bytes: u64,
    reclaimable_bytes: u64,
    ratio: f64,
    threshold: f64,
}

#[derive(Debug, Clone, Serialize)]
struct AdvisorReport {
    path: String,
    branch: String,
    ok: bool,
    bloat: Option<BloatSummary>,
    findings: Vec<AdvisorFinding>,
    slow_queries: Vec<SlowQueryEntry>,
}

pub fn run(ctx: &mut Ctx, args: &AdvisorArgs) -> CliResult<Exit> {
    if !(0.0..=1.0).contains(&args.bloat_threshold) {
        return Err(CliError::usage("--bloat-threshold must be between 0.0 and 1.0"));
    }
    let target = resolve_target(
        args.file.as_deref(),
        &TargetFlags {
            db: args.db.db.clone(),
            branch: args.branch.clone(),
            handle: None,
        },
    )?;

    let report = analyze_database(&target, args.bloat_threshold)?;

    if ctx.json {
        ctx.emit_json(&report)?;
    } else if report.findings.is_empty() && report.slow_queries.is_empty() {
        ctx.out_line(&format!("advisor: ok (no issues found on branch '{}')", report.branch));
    } else {
        ctx.out_line(&format!(
            "advisor: {} finding(s) on branch '{}'",
            report.findings.len(),
            report.branch
        ));
        for f in &report.findings {
            ctx.out_line(&format!("[{}] {}: {} — {}", f.severity, f.category, f.object, f.message));
            ctx.out_line(&format!("  {}", f.recommendation_sql));
        }
        if !report.slow_queries.is_empty() {
            ctx.out_line("top slow queries (pg_stat_statements):");
            for q in &report.slow_queries {
                let compact = q.query.split_whitespace().collect::<Vec<_>>().join(" ");
                ctx.out_line(&format!(
                    "  calls={} total={:.2}ms mean={:.2}ms  {}",
                    q.calls, q.total_exec_time_ms, q.mean_exec_time_ms, compact
                ));
            }
        }
    }

    Ok(Exit::OK)
}

fn analyze_database(target: &crate::paths::Target, bloat_threshold: f64) -> CliResult<AdvisorReport> {
    let mut findings = Vec::new();
    let bloat = collect_bloat(&target.db_path, bloat_threshold)?;
    if let Some(b) = &bloat {
        if b.reclaimable_bytes > 0 && b.ratio >= bloat_threshold {
            let pct = b.ratio * 100.0;
            let rec_bytes = humanize::bytes(b.reclaimable_bytes).unwrap_or_else(|_| format!("{} B", b.reclaimable_bytes));
            findings.push(AdvisorFinding {
                category: "bloat",
                severity: "warn",
                object: target.db_path.display().to_string(),
                message: format!("{rec_bytes} reclaimable ({pct:.1}% of file size)"),
                recommendation_sql: format!("-- Run shell command: pgarbor compact {}", target.db_path.display()),
            });
        }
    }

    let db = open_database(&target.db_path, &OpenSpec::read_only())?;
    let res = (|| -> CliResult<(String, Vec<AdvisorFinding>, Vec<SlowQueryEntry>)> {
        let branch = bind_branch(&db, target)?;
        let mut session = db
            .session(
                &branch,
                SessionOptions {
                    application_name: "pgarbor advisor".into(),
                    ..SessionOptions::default()
                },
            )
            .map_err(CliError::from)?;

        check_missing_primary_keys(&mut session, &mut findings)?;
        check_high_seq_scans(&mut session, &mut findings)?;
        check_duplicate_and_unused_indexes(&mut session, &mut findings)?;
        let slow_queries = collect_slow_queries(&mut session, &mut findings);

        session.close();
        Ok((branch, findings, slow_queries))
    })();
    let close_res = db.close().map_err(CliError::from);
    let (branch, findings, slow_queries) = res?;
    close_res?;

    Ok(AdvisorReport {
        path: target.db_path.display().to_string(),
        branch,
        ok: findings.is_empty(),
        bloat,
        findings,
        slow_queries,
    })
}

fn collect_bloat(path: &std::path::Path, threshold: f64) -> CliResult<Option<BloatSummary>> {
    let container = match open_container_readonly(path, VerifyLevel::Roots) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let manager = BranchManager::new(container);
    let summary = match manager.space() {
        Ok((_, space)) => {
            let ratio = if space.file_bytes > 0 {
                space.reclaimable_bytes as f64 / space.file_bytes as f64
            } else {
                0.0
            };
            Some(BloatSummary {
                file_bytes: space.file_bytes,
                reachable_bytes: space.reachable_bytes,
                garbage_bytes: space.garbage_bytes,
                reclaimable_bytes: space.reclaimable_bytes,
                ratio,
                threshold,
            })
        }
        Err(_) => None,
    };
    Ok(summary)
}

fn query_text_rows(session: &mut Session, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    crate::cmd::dump::text_rows(session, sql).map_err(|e| e.message)
}

fn check_missing_primary_keys(session: &mut Session, findings: &mut Vec<AdvisorFinding>) -> CliResult<()> {
    let sql = "\
        SELECT n.nspname, c.relname \
        FROM pg_catalog.pg_class c \
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
        WHERE c.relkind = 'r' \
          AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
          AND n.nspname NOT LIKE 'pg_toast%' \
          AND NOT EXISTS ( \
              SELECT 1 FROM pg_catalog.pg_constraint con \
              WHERE con.conrelid = c.oid AND con.contype = 'p' \
          ) \
        ORDER BY n.nspname, c.relname";
    let Ok(rows) = query_text_rows(session, sql) else {
        return Ok(());
    };
    for row in rows {
        let (Some(Some(schema)), Some(Some(table))) = (row.first(), row.get(1)) else {
            continue;
        };
        let qschema = quote_ident(schema)?;
        let qtable = quote_ident(table)?;
        let qualified = format!("{qschema}.{qtable}");
        findings.push(AdvisorFinding {
            category: "missing_primary_key",
            severity: "warn",
            object: format!("{schema}.{table}"),
            message: "table has no primary key".to_string(),
            recommendation_sql: format!("ALTER TABLE {qualified} ADD COLUMN id BIGSERIAL PRIMARY KEY;"),
        });
    }
    Ok(())
}

fn check_high_seq_scans(session: &mut Session, findings: &mut Vec<AdvisorFinding>) -> CliResult<()> {
    let sql = "\
        SELECT schemaname, relname, seq_scan, idx_scan, n_live_tup \
        FROM pg_catalog.pg_stat_user_tables \
        ORDER BY seq_scan DESC, schemaname, relname";
    let Ok(rows) = query_text_rows(session, sql) else {
        return Ok(());
    };
    for row in rows {
        let (Some(Some(schema)), Some(Some(table))) = (row.first(), row.get(1)) else {
            continue;
        };
        let seq_scan: i64 = row.get(2).and_then(|v| v.as_deref()).and_then(|s| s.parse().ok()).unwrap_or(0);
        let idx_scan: i64 = row.get(3).and_then(|v| v.as_deref()).and_then(|s| s.parse().ok()).unwrap_or(0);
        let live_tup: i64 = row.get(4).and_then(|v| v.as_deref()).and_then(|s| s.parse().ok()).unwrap_or(0);
        if seq_scan >= 10 && seq_scan > idx_scan.saturating_mul(2) {
            let qschema = quote_ident(schema)?;
            let qtable = quote_ident(table)?;
            findings.push(AdvisorFinding {
                category: "high_seq_scan",
                severity: "warn",
                object: format!("{schema}.{table}"),
                message: format!("{seq_scan} sequential scans vs {idx_scan} index scans ({live_tup} live rows)"),
                recommendation_sql: format!(
                    "CREATE INDEX ON {qschema}.{qtable} (<filter_column>); -- or ANALYZE {qschema}.{qtable};"
                ),
            });
        }
    }
    Ok(())
}

/// Normalize a `CREATE [UNIQUE] INDEX <name> ON <table> ...` definition by stripping the index
/// name so duplicate index definitions on the same table compare equal.
fn normalize_index_def(indexdef: &str) -> String {
    let compact = indexdef.split_whitespace().collect::<Vec<_>>().join(" ");
    let upper = compact.to_ascii_uppercase();
    let Some(on_pos) = upper.find(" ON ") else {
        return upper;
    };
    let unique = if upper[..on_pos].contains("UNIQUE") {
        "UNIQUE "
    } else {
        ""
    };
    format!("{unique}{}", &compact[on_pos + 1..])
}

fn check_duplicate_and_unused_indexes(session: &mut Session, findings: &mut Vec<AdvisorFinding>) -> CliResult<()> {
    // Collect constraint-backed index names so we do not recommend dropping PK/UNIQUE constraints.
    let mut constraint_indexes = BTreeSet::new();
    let con_sql = "\
        SELECT n.nspname, i.relname \
        FROM pg_catalog.pg_constraint con \
        JOIN pg_catalog.pg_class i ON i.oid = con.conindid \
        JOIN pg_catalog.pg_namespace n ON n.oid = i.relnamespace \
        WHERE con.contype IN ('p', 'u')";
    if let Ok(rows) = query_text_rows(session, con_sql) {
        for row in rows {
            if let (Some(Some(s)), Some(Some(n))) = (row.first(), row.get(1)) {
                constraint_indexes.insert((s.clone(), n.clone()));
            }
        }
    }

    // Duplicate indexes: exact same (schema, table, normalized key definition).
    let idx_sql = "\
        SELECT schemaname, tablename, indexname, indexdef \
        FROM pg_catalog.pg_indexes \
        WHERE schemaname NOT IN ('pg_catalog', 'information_schema') \
        ORDER BY schemaname, tablename, indexname";
    if let Ok(rows) = query_text_rows(session, idx_sql) {
        let mut groups: BTreeMap<(String, String, String), Vec<String>> = BTreeMap::new();
        for row in rows {
            let (Some(Some(schema)), Some(Some(table)), Some(Some(index)), Some(Some(def))) =
                (row.first(), row.get(1), row.get(2), row.get(3))
            else {
                continue;
            };
            let key = (schema.clone(), table.clone(), normalize_index_def(def));
            groups.entry(key).or_default().push(index.clone());
        }
        for ((schema, table, _norm), names) in groups {
            if names.len() <= 1 {
                continue;
            }
            // Prefer keeping a constraint-backed index, otherwise the first alphabetically.
            let keep = names
                .iter()
                .find(|n| constraint_indexes.contains(&(schema.clone(), (*n).clone())))
                .unwrap_or(&names[0]);
            for name in &names {
                if name == keep {
                    continue;
                }
                let qschema = quote_ident(&schema)?;
                let qindex = quote_ident(name)?;
                findings.push(AdvisorFinding {
                    category: "duplicate_index",
                    severity: "warn",
                    object: format!("{schema}.{name}"),
                    message: format!("duplicate of index '{schema}.{keep}' on table '{schema}.{table}'"),
                    recommendation_sql: format!("DROP INDEX {qschema}.{qindex};"),
                });
            }
        }
    }

    // Unused indexes on tables that have seen reads or live rows.
    let unused_sql = "\
        SELECT i.schemaname, i.relname, i.indexrelname, i.idx_scan, t.seq_scan, t.n_live_tup \
        FROM pg_catalog.pg_stat_user_indexes i \
        JOIN pg_catalog.pg_stat_user_tables t \
          ON t.schemaname = i.schemaname AND t.relname = i.relname \
        WHERE i.idx_scan = 0 AND (t.seq_scan > 0 OR t.n_live_tup > 0) \
        ORDER BY i.schemaname, i.relname, i.indexrelname";
    if let Ok(rows) = query_text_rows(session, unused_sql) {
        for row in rows {
            let (Some(Some(schema)), Some(Some(table)), Some(Some(index))) =
                (row.first(), row.get(1), row.get(2))
            else {
                continue;
            };
            if constraint_indexes.contains(&(schema.clone(), index.clone())) {
                continue;
            }
            let qschema = quote_ident(schema)?;
            let qindex = quote_ident(index)?;
            findings.push(AdvisorFinding {
                category: "unused_index",
                severity: "info",
                object: format!("{schema}.{index}"),
                message: format!("index on '{schema}.{table}' has 0 recorded scans"),
                recommendation_sql: format!("DROP INDEX {qschema}.{qindex};"),
            });
        }
    }

    Ok(())
}

fn collect_slow_queries(session: &mut Session, findings: &mut Vec<AdvisorFinding>) -> Vec<SlowQueryEntry> {
    let sql = "\
        SELECT query, calls, total_exec_time, mean_exec_time \
        FROM pg_catalog.pg_stat_statements \
        ORDER BY total_exec_time DESC \
        LIMIT 5";
    let Ok(rows) = query_text_rows(session, sql) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for row in rows {
        let Some(Some(query)) = row.first() else {
            continue;
        };
        let calls: i64 = row.get(1).and_then(|v| v.as_deref()).and_then(|s| s.parse().ok()).unwrap_or(0);
        let total_ms: f64 = row.get(2).and_then(|v| v.as_deref()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let mean_ms: f64 = row.get(3).and_then(|v| v.as_deref()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
        let compact = query.split_whitespace().collect::<Vec<_>>().join(" ");
        entries.push(SlowQueryEntry {
            query: compact.clone(),
            calls,
            total_exec_time_ms: total_ms,
            mean_exec_time_ms: mean_ms,
        });
        if mean_ms >= 50.0 {
            findings.push(AdvisorFinding {
                category: "slow_query",
                severity: "warn",
                object: format!("{calls} calls ({mean_ms:.2} ms mean)"),
                message: format!("slow query ({total_ms:.2} ms total)"),
                recommendation_sql: format!("EXPLAIN (ANALYZE, BUFFERS) {compact};"),
            });
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::Database;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DB_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_db_path(dir: &std::path::Path, prefix: &str) -> std::path::PathBuf {
        let seq = TEST_DB_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tid = format!("{:?}", std::thread::current().id())
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>();
        dir.join(format!("{prefix}-{pid}-{tid}-{seq}.pga"))
    }

    #[test]
    fn normalizes_duplicate_index_definitions() {
        let a = "CREATE INDEX idx_users_email_a ON public.users USING btree (email)";
        let b = "CREATE INDEX idx_users_email_b ON public.users USING btree (email)";
        let c = "CREATE UNIQUE INDEX idx_users_email_u ON public.users USING btree (email)";
        assert_eq!(normalize_index_def(a), normalize_index_def(b));
        assert_ne!(normalize_index_def(a), normalize_index_def(c));
    }

    #[test]
    fn detects_missing_pk_and_duplicate_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = unique_db_path(dir.path(), "advisor");
        let db = Database::open_or_create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query(
            "CREATE TABLE no_pk (a int, b text); \
             CREATE TABLE with_pk (id int PRIMARY KEY, email text); \
             CREATE INDEX idx_email_1 ON with_pk (email); \
             CREATE INDEX idx_email_2 ON with_pk (email);",
        )
        .expect("seed");
        s.close();
        db.close().expect("close");
        drop(db);

        let target = crate::paths::Target {
            db_path,
            branch: None,
            env_branch: None,
            from_handle: None,
        };
        let report = analyze_database(&target, 0.99).expect("analyze");
        assert!(!report.ok);
        let pk_finding = report
            .findings
            .iter()
            .find(|f| f.category == "missing_primary_key" && f.object == "public.no_pk");
        assert!(pk_finding.is_some(), "missing PK not reported: {:?}", report.findings);
        assert!(pk_finding.unwrap().recommendation_sql.contains("ALTER TABLE"));

        let dup_finding = report
            .findings
            .iter()
            .find(|f| f.category == "duplicate_index");
        assert!(dup_finding.is_some(), "duplicate index not reported: {:?}", report.findings);
        assert!(dup_finding.unwrap().recommendation_sql.contains("DROP INDEX"));
    }

    #[test]
    fn clean_database_reports_no_findings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = unique_db_path(dir.path(), "clean");
        let db = Database::open_or_create(&db_path, pgarbor::OpenOptions::default()).expect("create db");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query(
            "CREATE TABLE accounts (id int PRIMARY KEY, email text UNIQUE);",
        )
        .expect("seed");
        s.close();
        db.close().expect("close");
        drop(db);

        let target = crate::paths::Target {
            db_path,
            branch: None,
            env_branch: None,
            from_handle: None,
        };
        let report = analyze_database(&target, 0.99).expect("analyze");
        assert!(report.ok, "unexpected findings: {:?}", report.findings);
        assert!(report.findings.is_empty());
    }
}
