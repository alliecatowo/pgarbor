//! `pgarbor branch diff`: schema changes of a branch since its fork point, another branch or a snapshot.
use std::collections::BTreeMap;

use clap::{Args, ValueEnum};
use pgarbor::{render_diff, ChangeKind, Database, DiffBase, SchemaChange, SessionOptions};
use pgarbor_branches::compare::{diff_trees, KeyDiffSample, SpaceKind};
use pgarbor_branches::{BranchRef, CompareOptions};
use serde::Serialize;

use crate::branch_ops::{self, BranchOp};
use crate::cli::{BranchDiffArgs, DbFlag};
use crate::cmd::branch::hints::explain_branch_error;
use crate::cmd::dump::{required, text_rows};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::paths;
use crate::reports::BranchDiffReport;

#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BranchDiffFormat {
    /// Human-readable schema diff text.
    #[default]
    Text,
    /// Machine-readable schema diff JSON.
    Json,
    /// Structured schema and row diff trace with hazard and rollback hints for agents.
    AgentTrace,
}

#[derive(Args, Debug)]
pub struct BranchDiffCliArgs {
    /// Branch whose schema changes to show.
    pub name: String,
    /// Compare with the head of this branch instead of the fork point.
    #[arg(long, value_name = "BRANCH", conflicts_with = "snapshot")]
    pub against: Option<String>,
    /// Compare with this named snapshot of the branch instead of the fork point.
    #[arg(long, value_name = "LABEL")]
    pub snapshot: Option<String>,
    /// Output format: `text`, `json`, or `agent-trace` (structured JSON for autonomous agents).
    #[arg(long, value_enum, default_value_t = BranchDiffFormat::Text)]
    pub format: BranchDiffFormat,
    #[command(flatten)]
    pub db: DbFlag,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentTraceReport {
    pub format: &'static str,
    pub version: u32,
    pub branch: String,
    pub base: AgentTraceBase,
    pub head_seq: u64,
    pub identical: bool,
    pub destructive: bool,
    pub schema_changes: Vec<AgentSchemaChange>,
    pub row_changes: AgentRowChanges,
    pub sequences_changed: u64,
    pub hazards: Vec<AgentHazard>,
    pub suggested_rollback: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentTraceBase {
    pub kind: &'static str,
    pub name: Option<String>,
    pub seq: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentSchemaChange {
    pub kind: ChangeKind,
    pub object_type: &'static str,
    pub name: String,
    pub details: Vec<String>,
    pub destructive: bool,
    pub hazard: Option<String>,
    pub suggested_rollback: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AgentRowChanges {
    pub tables_changed: usize,
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub truncated: bool,
    pub tables: Vec<AgentTableRowDiff>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentTableRowDiff {
    pub table: String,
    pub oid: u32,
    pub only_in_base: u64,
    pub only_in_head: u64,
    pub changed: u64,
    pub samples: Vec<KeyDiffSample>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentHazard {
    pub severity: &'static str,
    pub rule: &'static str,
    pub object: String,
    pub message: String,
}

pub fn diff(ctx: &mut Ctx, args: &BranchDiffCliArgs) -> CliResult<Exit> {
    if args.format == BranchDiffFormat::AgentTrace {
        let path = paths::resolve_db(None, args.db.db.as_deref())?;
        let db = open_database(&path, &OpenSpec::read_only())?;
        let res = diff_agent_trace_on(ctx, &db, args);
        let close_res = db.close().map_err(CliError::from);
        let exit = res?;
        close_res?;
        return Ok(exit);
    }
    let prev_json = ctx.json;
    if args.format == BranchDiffFormat::Json {
        ctx.json = true;
    }
    let res = branch_ops::run(
        ctx,
        &args.db,
        BranchOp::Diff { name: args.name.clone(), against: args.against.clone(), snapshot: args.snapshot.clone() },
    );
    ctx.json = prev_json;
    res
}

pub(crate) fn diff_on(ctx: &mut Ctx, db: &Database, args: &BranchDiffArgs) -> CliResult<Exit> {
    let (base, label) = match (&args.against, &args.snapshot) {
        (Some(other), _) => (DiffBase::Branch(BranchRef::name(other.clone())), format!("branch \"{other}\"")),
        (None, Some(snap)) => (DiffBase::Snapshot(snap.clone()), format!("snapshot \"{snap}\"")),
        (None, None) => (DiffBase::ForkPoint, "the fork point".to_string()),
    };
    let diff = db.diff_branch(&args.name, &base).map_err(|error| {
        let no_fork = base == DiffBase::ForkPoint && error.sqlstate == pgarbor::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
        let mut cli = CliError::from(error);
        if no_fork {
            cli.hint = Some("pass --against BRANCH or --snapshot LABEL to choose what to compare with".to_string());
        }
        explain_branch_error(cli, db, false)
    })?;

    if ctx.json {
        ctx.emit_json(&BranchDiffReport {
            branch: diff.branch,
            against: args.against.clone(),
            snapshot: args.snapshot.clone(),
            base_seq: diff.base_seq,
            head_seq: diff.head_seq,
            schema: diff.schema,
        })?;
        return Ok(Exit::OK);
    }
    ctx.out_line(&format!(
        "schema of \"{}\" (commit {}) compared with {label} (commit {})",
        diff.branch, diff.head_seq, diff.base_seq
    ));
    if diff.schema.is_empty() {
        ctx.out_line("no schema changes");
    } else {
        for line in render_diff(&diff.schema).lines() {
            ctx.out_line(&crate::style::diff_line(ctx.color_out, line));
        }
    }
    Ok(Exit::OK)
}

fn diff_agent_trace_on(ctx: &mut Ctx, db: &Database, args: &BranchDiffCliArgs) -> CliResult<Exit> {
    let (base, base_kind, base_name) = match (&args.against, &args.snapshot) {
        (Some(other), _) => (DiffBase::Branch(BranchRef::name(other.clone())), "branch", Some(other.clone())),
        (None, Some(snap)) => (DiffBase::Snapshot(snap.clone()), "snapshot", Some(snap.clone())),
        (None, None) => (DiffBase::ForkPoint, "fork_point", None),
    };
    let report = build_agent_trace(db, &args.name, &base, base_kind, base_name)?;
    ctx.emit_json(&report)?;
    Ok(Exit::OK)
}

pub(crate) fn build_agent_trace(
    db: &Database,
    branch: &str,
    base: &DiffBase,
    base_kind: &'static str,
    base_name: Option<String>,
) -> CliResult<AgentTraceReport> {
    let diff = db.diff_branch(branch, base).map_err(|error| {
        let no_fork = *base == DiffBase::ForkPoint && error.sqlstate == pgarbor::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
        let mut cli = CliError::from(error);
        if no_fork {
            cli.hint = Some("pass --against BRANCH or --snapshot LABEL to choose what to compare with".to_string());
        }
        explain_branch_error(cli, db, false)
    })?;

    let roots = db.engine().branches().diff_roots(&BranchRef::name(branch), base).map_err(CliError::from)?;
    let (spaces, truncated) = diff_trees(
        &roots.snapshot,
        roots.base_root,
        roots.head_root,
        &CompareOptions { max_differences: 100_000, samples_per_space: 5, include_pages: false },
    )
    .map_err(CliError::from)?;

    let mut rel_names = rel_name_map(db, branch);
    if let Some(other) = base_name.as_deref().filter(|_| base_kind == "branch") {
        for (oid, name) in rel_name_map(db, other) {
            rel_names.entry(oid).or_insert(name);
        }
    }

    let mut row_changes = AgentRowChanges { truncated, ..AgentRowChanges::default() };
    let mut sequences_changed = 0u64;
    for sp in spaces {
        match sp.space {
            SpaceKind::Sequences => {
                sequences_changed = sp.only_in_a + sp.only_in_b + sp.changed;
            }
            SpaceKind::Relation(oid) => {
                let (label, is_table) = rel_names
                    .get(&oid)
                    .map(|(n, kind)| (n.clone(), matches!(kind.as_str(), "r" | "p" | "m")))
                    .unwrap_or_else(|| (format!("oid:{oid}"), true));
                if !is_table {
                    continue;
                }
                row_changes.deleted += sp.only_in_a;
                row_changes.inserted += sp.only_in_b;
                row_changes.updated += sp.changed;
                row_changes.tables.push(AgentTableRowDiff {
                    table: label,
                    oid,
                    only_in_base: sp.only_in_a,
                    only_in_head: sp.only_in_b,
                    changed: sp.changed,
                    samples: sp.samples,
                });
            }
            _ => {}
        }
    }
    row_changes.tables_changed = row_changes.tables.len();

    let (schema_changes, mut hazards) = classify_schema_changes(&diff.schema);
    if row_changes.deleted > 0 {
        hazards.push(AgentHazard {
            severity: "medium",
            rule: "rows_deleted",
            object: diff.branch.clone(),
            message: format!("{} row(s) deleted relative to base", row_changes.deleted),
        });
    }
    let destructive = schema_changes.iter().any(|c| c.destructive);
    let identical = schema_changes.is_empty() && row_changes.tables_changed == 0 && sequences_changed == 0;

    let mut suggested_rollback = Vec::new();
    match (base_kind, base_name.as_deref()) {
        ("fork_point", _) => suggested_rollback.push(format!("pgarbor branch reset {} --to-fork --yes", diff.branch)),
        ("branch", Some(other)) => suggested_rollback.push(format!("pgarbor branch reset {} --to-branch {other} --yes", diff.branch)),
        ("snapshot", Some(snap)) => suggested_rollback.push(format!("pgarbor branch reset {} --to-snapshot {snap} --yes", diff.branch)),
        _ => {}
    }

    Ok(AgentTraceReport {
        format: "agent-trace",
        version: 1,
        branch: diff.branch,
        base: AgentTraceBase { kind: base_kind, name: base_name, seq: diff.base_seq },
        head_seq: diff.head_seq,
        identical,
        destructive,
        schema_changes,
        row_changes,
        sequences_changed,
        hazards,
        suggested_rollback,
    })
}

fn rel_name_map(db: &Database, branch: &str) -> BTreeMap<u32, (String, String)> {
    let mut map = BTreeMap::new();
    let Ok(mut s) = db.session(branch, SessionOptions { application_name: "pgarbor agent-trace".into(), ..SessionOptions::default() }) else {
        return map;
    };
    if let Ok(rows) = text_rows(&mut s, "SELECT c.oid, n.nspname, c.relname, c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid >= 16384") {
        for r in rows {
            if let (Ok(oid_s), Ok(ns), Ok(rn), Ok(rk)) = (required(&r, 0), required(&r, 1), required(&r, 2), required(&r, 3)) {
                if let Ok(oid) = oid_s.parse::<u32>() {
                    map.insert(oid, (format!("{ns}.{rn}"), rk.to_string()));
                }
            }
        }
    }
    s.close();
    map
}

fn classify_schema_changes(changes: &[SchemaChange]) -> (Vec<AgentSchemaChange>, Vec<AgentHazard>) {
    let mut out = Vec::with_capacity(changes.len());
    let mut hazards = Vec::new();
    for ch in changes {
        let is_destructive = matches!(
            (ch.kind, ch.object_type),
            (ChangeKind::Removed, "table" | "column" | "type" | "domain" | "schema" | "sequence")
        ) || (ch.kind == ChangeKind::Modified
            && ch.object_type == "column"
            && ch.details.iter().any(|d| d.starts_with("type ")));

        let hazard = if ch.kind == ChangeKind::Removed {
            match ch.object_type {
                "table" => Some(("high", "drop_table", format!("removing table {} drops all of its rows", ch.name))),
                "column" => Some(("high", "drop_column", format!("removing column {} discards column data", ch.name))),
                "type" | "domain" => Some(("high", "drop_type", format!("removing {} {} is destructive", ch.object_type, ch.name))),
                "schema" => Some(("high", "drop_schema", format!("removing schema {} is destructive", ch.name))),
                "sequence" => Some(("medium", "drop_sequence", format!("removing sequence {} drops sequence state", ch.name))),
                _ => None,
            }
        } else if ch.kind == ChangeKind::Modified && ch.object_type == "column" && ch.details.iter().any(|d| d.starts_with("type ")) {
            Some(("high", "alter_column_type", format!("changing type of column {} may rewrite data", ch.name)))
        } else {
            None
        };

        if let Some((severity, rule, ref msg)) = hazard {
            hazards.push(AgentHazard { severity, rule, object: ch.name.clone(), message: msg.clone() });
        }

        let rollback = match (ch.kind, ch.object_type) {
            (ChangeKind::Added, "table") => format!("DROP TABLE {};", ch.name),
            (ChangeKind::Added, "column") => format!("-- drop added column {}", ch.name),
            (ChangeKind::Added, "index") => format!("DROP INDEX {};", ch.name),
            (ChangeKind::Added, "view") => format!("DROP VIEW {};", ch.name),
            (ChangeKind::Added, "schema") => format!("DROP SCHEMA {};", ch.name),
            (ChangeKind::Removed, _) => format!("-- restore removed {} {} from base snapshot/branch", ch.object_type, ch.name),
            (ChangeKind::Modified, _) => format!("-- revert {} {} to base definition", ch.object_type, ch.name),
            _ => format!("-- revert {:?} {} {}", ch.kind, ch.object_type, ch.name),
        };

        out.push(AgentSchemaChange {
            kind: ch.kind,
            object_type: ch.object_type,
            name: ch.name.clone(),
            details: ch.details.clone(),
            destructive: is_destructive,
            hazard: hazard.map(|(_, _, m)| m),
            suggested_rollback: rollback,
        });
    }
    (out, hazards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::OpenOptions;
    use tempfile::TempDir;

    fn exec_sql(db: &Database, branch: &str, sql: &str) {
        let mut s = db.session(branch, SessionOptions::default()).unwrap();
        let out = s.simple_query_raw(sql);
        s.close();
        assert!(out.error.is_none(), "sql failed: {sql}: {:?}", out.error);
    }

    #[test]
    fn agent_trace_emits_structured_json_and_row_counts() {
        let dir = TempDir::new().unwrap();
        let db = Database::create(dir.path().join("t.pga"), OpenOptions::default()).unwrap();
        exec_sql(&db, "main", "CREATE TABLE items (id integer PRIMARY KEY, label text); INSERT INTO items VALUES (1, 'a'), (2, 'b');");
        db.create_branch("feat", "main").unwrap();
        exec_sql(&db, "feat", "ALTER TABLE items ADD COLUMN extra text; INSERT INTO items VALUES (3, 'c', 'x');");

        let report = build_agent_trace(&db, "feat", &DiffBase::ForkPoint, "fork_point", None).unwrap();
        assert_eq!(report.format, "agent-trace");
        assert_eq!(report.version, 1);
        assert_eq!(report.branch, "feat");
        assert_eq!(report.base.kind, "fork_point");
        assert!(!report.identical);
        assert!(!report.destructive);
        assert!(report.schema_changes.iter().any(|c| c.object_type == "column" && c.name == "public.items.extra"));
        assert!(report.row_changes.inserted >= 1);
        assert!(!report.suggested_rollback.is_empty());

        let json = serde_json::to_value(&report).unwrap();
        assert!(json["schema_changes"].is_array());
        assert!(json["row_changes"]["tables"].is_array());
        assert!(json["hazards"].is_array());
        assert!(json["suggested_rollback"].is_array());
        db.close().unwrap();
    }

    #[test]
    fn agent_trace_flags_destructive_drops() {
        let dir = TempDir::new().unwrap();
        let db = Database::create(dir.path().join("t.pga"), OpenOptions::default()).unwrap();
        exec_sql(&db, "main", "CREATE TABLE legacy (id integer PRIMARY KEY, old_col text); INSERT INTO legacy VALUES (1, 'v');");
        db.create_branch("drop-it", "main").unwrap();
        exec_sql(&db, "drop-it", "DROP TABLE legacy;");

        let report = build_agent_trace(&db, "drop-it", &DiffBase::Branch(BranchRef::name("main")), "branch", Some("main".into())).unwrap();
        assert!(report.destructive);
        assert!(report.schema_changes.iter().any(|c| c.destructive && c.object_type == "table" && c.name == "public.legacy"));
        assert!(report.hazards.iter().any(|h| h.rule == "drop_table"));
        assert!(report.suggested_rollback[0].contains("--to-branch main"));
        db.close().unwrap();
    }
}
