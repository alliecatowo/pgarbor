use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Args, Subcommand, ValueEnum};

use super::{
    BranchApplyArgs, BranchCompareArgs, BranchDeleteArgs, BranchDetachArgs, BranchExportArgs,
    BranchPurgeArgs, BranchReleaseForkArgs, BranchRenameArgs, BranchResetArgs, BranchRestoreArgs,
    BranchServeArgs, BranchSetDefaultArgs, BranchTarget, DbFlag, LevelArg, SnapshotCommand,
    TargetFlags,
};

/// Subcommands for `pgarbor guard`.
#[derive(Subcommand, Debug)]
pub enum GuardCommand {
    /// Check an inline SQL string, SQL file, or stdin (`-`) against policy rules.
    #[command(after_help = "Examples:\n  pgarbor guard check 'DELETE FROM users' --block-unbounded-dml\n  pgarbor guard check query.sql --deny-tables secrets --mask-columns email")]
    Check(GuardCheckArgs),
}

/// Arguments for `pgarbor guard check`.
#[derive(Args, Debug)]
pub struct GuardCheckArgs {
    /// Inline SQL string, path to a SQL file, or `-` for stdin.
    #[arg(value_name = "SQL_OR_FILE")]
    pub target: String,
    /// Optional database file used for live `EXPLAIN (FORMAT JSON)` row-limit checks.
    #[arg(long = "db", value_name = "FILE")]
    pub db: Option<PathBuf>,
    /// Branch to run live `EXPLAIN` checks against (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Optional TOML policy file configuring guard rules.
    #[arg(long, value_name = "FILE")]
    pub policy: Option<PathBuf>,
    /// Block `UPDATE` and `DELETE` statements without a top-level `WHERE` clause.
    #[arg(long)]
    pub block_unbounded_dml: bool,
    /// Block DDL statements such as `CREATE`, `ALTER`, `DROP`, and `TRUNCATE`.
    #[arg(long)]
    pub block_ddl: bool,
    /// Block `TRUNCATE` statements.
    #[arg(long)]
    pub block_truncate: bool,
    /// Block `DROP` statements.
    #[arg(long)]
    pub block_drop: bool,
    /// Reject explainable statements whose estimated `Plan Rows` exceeds this limit.
    #[arg(long, value_name = "N")]
    pub max_estimated_rows: Option<u64>,
    /// Comma-separated list of denied table names (repeatable).
    #[arg(long = "deny-tables", value_name = "TABLES", value_delimiter = ',', action = ArgAction::Append)]
    pub deny_tables: Vec<String>,
    /// Comma-separated list of column names that must be masked or omitted (repeatable).
    #[arg(long = "mask-columns", value_name = "COLUMNS", value_delimiter = ',', action = ArgAction::Append)]
    pub mask_columns: Vec<String>,
}

/// Arguments for `pgarbor advisor`.
#[derive(Args, Debug)]
pub struct AdvisorArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Branch to analyze (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Reclaimable-space ratio (0.0..=1.0) above which compaction is recommended.
    #[arg(long, default_value_t = 0.25, value_name = "RATIO")]
    pub bloat_threshold: f64,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct FileArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct StatusArgs {
    #[command(flatten)]
    pub file: FileArgs,
    /// Refresh status every SECONDS (default 2) until Ctrl-C.
    #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "2", require_equals = true)]
    pub watch: Option<f64>,
}

/// Client to open a branch connection with.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenClient {
    /// Print the connection URL.
    #[default]
    Url,
    /// Open with `psql`.
    Psql,
    /// Open with TablePlus (`tableplus://`).
    Tableplus,
    /// Open with DBeaver (`dbeaver://`).
    Dbeaver,
    /// Open with DataGrip (`datagrip://`).
    Datagrip,
    /// Open with pgAdmin (`pgadmin4://`).
    Pgadmin,
    /// Start the local PGArbor dashboard for the database directory.
    Dashboard,
}

/// Arguments for `pgarbor open`.
#[derive(Args, Debug)]
pub struct OpenArgs {
    /// Client to open (default: `url`).
    #[arg(value_enum, default_value_t = OpenClient::Url)]
    pub client: OpenClient,
    /// Branch to connect to (default: the served or default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Role put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub user: String,
    /// Database name put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub database: String,
    /// Host to use when reporting a stored (non-live) branch port.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Print the URI or command without spawning a client or browser.
    #[arg(long)]
    pub print: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Arguments for `pgarbor mcp`.
#[derive(Args, Debug)]
pub struct McpArgs {
    /// Database file to expose over MCP stdio JSON-RPC.
    #[arg(value_name = "DB_PATH")]
    pub file: PathBuf,
    /// Default branch for queries and introspection.
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Open the database read-only and refuse write operations and branch mutations.
    #[arg(long)]
    pub read_only: bool,
    /// Create the database file if it does not exist.
    #[arg(long)]
    pub create: bool,
    /// Additional branch name to treat as protected (repeatable).
    #[arg(long = "protect", value_name = "BRANCH", action = ArgAction::Append)]
    pub protect: Vec<String>,
    /// Allow direct writes on protected branches without per-call confirm_protected.
    #[arg(long)]
    pub allow_protected_writes: bool,
    /// Append JSONL audit records for MCP tool calls to this path.
    #[arg(long, value_name = "PATH")]
    pub audit_log: Option<PathBuf>,
    /// Print (or --write) ready-to-paste MCP client config and exit without starting stdio.
    #[arg(long, value_name = "CLIENT", value_parser = [
        clap::builder::PossibleValue::new("claude").help("Claude Code / Claude Desktop MCP config"),
        clap::builder::PossibleValue::new("cursor").help("Cursor MCP config"),
        clap::builder::PossibleValue::new("codex").help("OpenAI Codex MCP config"),
        clap::builder::PossibleValue::new("windsurf").help("Windsurf MCP config"),
        clap::builder::PossibleValue::new("vscode").help("VS Code MCP config"),
        clap::builder::PossibleValue::new("all").help("All supported MCP clients"),
    ])]
    pub setup: Option<String>,
    /// With --setup, write the generated config directly to the client's config file.
    #[arg(long, requires = "setup")]
    pub write: bool,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct InspectArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Show logical and physical size, reclaimable bytes, and the bytes each branch retains.
    #[arg(long)]
    pub space: bool,
    /// Decode one page (id) and print its header, kind and keys.
    #[arg(long, value_name = "ID")]
    pub page: Option<u64>,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct VerifyArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// How much of the file to check.
    #[arg(long, value_enum, default_value_t = LevelArg::Full)]
    pub level: LevelArg,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct CompactArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct DumpArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub target: TargetFlags,
    /// Output file (default stdout).
    #[arg(short = 'o', long, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Dump only object definitions, no data.
    #[arg(short = 's', long, conflicts_with = "data_only")]
    pub schema_only: bool,
    /// Dump only data, no object definitions.
    #[arg(short = 'a', long)]
    pub data_only: bool,
    /// Emit data as `COPY ... FROM stdin` blocks instead of INSERT statements.
    #[arg(long)]
    pub copy: bool,
    /// Do not write the COMMENT statements of any object.
    #[arg(long)]
    pub no_comments: bool,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct ImportArgs {
    /// SQL file to run, or `-` for stdin.
    pub input: PathBuf,
    #[command(flatten)]
    pub target: TargetFlags,
    /// Create the database file if it does not exist.
    #[arg(long)]
    pub create: bool,
    /// Keep going after an error.
    #[arg(long)]
    pub continue_on_error: bool,
    /// Run everything in one transaction (all or nothing).
    #[arg(long)]
    pub single_transaction: bool,
}

/// Arguments for `pgarbor history`.
#[derive(Args, Debug)]
pub struct HistoryArgs {
    /// Branch whose recorded history to show.
    pub branch: String,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Subcommands for `pgarbor migrate`.
#[derive(Subcommand, Debug)]
pub enum MigrateCommand {
    /// Analyze a SQL migration for hazards, test it on an ephemeral branch, and diff the result.
    #[command(after_help = "Examples:\n  pgarbor migrate check migration.sql --db app.pga\n  pgarbor migrate check migration.sql --db app.pga --branch main --strict")]
    Check(MigrateCheckArgs),
}

/// Arguments for `pgarbor migrate check`.
#[derive(Args, Debug)]
pub struct MigrateCheckArgs {
    /// SQL migration file to check (`-` reads stdin).
    #[arg(value_name = "SQL_FILE")]
    pub file: PathBuf,
    #[command(flatten)]
    pub db: DbFlag,
    /// Source branch to fork the ephemeral scratch branch from (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Exit non-zero if any `high` severity hazard is detected.
    #[arg(long)]
    pub strict: bool,
}

/// Arguments for `pgarbor diff-sql`.
#[derive(Args, Debug)]
pub struct DiffSqlArgs {
    /// Branch whose schema changes to emit as SQL DDL.
    pub branch: String,
    /// Compare with the head of this branch instead of the fork point.
    #[arg(long, value_name = "BASE", conflicts_with = "snapshot")]
    pub against: Option<String>,
    /// Compare with this named snapshot of the branch instead of the fork point.
    #[arg(long, value_name = "LABEL")]
    pub snapshot: Option<String>,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Arguments for `pgarbor plan-diff`.
#[derive(Args, Debug)]
pub struct PlanDiffArgs {
    /// First (baseline) branch.
    #[arg(value_name = "BRANCH_A")]
    pub branch_a: String,
    /// Second (candidate) branch.
    #[arg(value_name = "BRANCH_B")]
    pub branch_b: String,
    /// Inline SQL query string or path to a SQL file.
    #[arg(long, value_name = "QUERY_OR_FILE")]
    pub sql: String,
    #[command(flatten)]
    pub db: DbFlag,
    /// Execute statements using EXPLAIN (ANALYZE, FORMAT TEXT) to compare actual runtimes.
    #[arg(long)]
    pub analyze: bool,
}

/// Arguments for `pgarbor run`.
#[derive(Args, Debug)]
pub struct RunArgs {
    /// Use (or create) this named branch (default expiry: 7d).
    #[arg(short = 'b', long, value_name = "NAME", conflicts_with = "ephemeral")]
    pub branch: Option<String>,
    /// Create a temporary ephemeral branch (default expiry: 24h).
    #[arg(long)]
    pub ephemeral: bool,
    /// Source branch to fork from when creating a branch (default: the default branch).
    #[arg(long, value_name = "BRANCH")]
    pub from: Option<String>,
    /// Expiry duration (e.g. `2h`, `7d`; default: 24h for --ephemeral, 7d otherwise).
    #[arg(long, value_name = "DURATION")]
    pub expires: Option<String>,
    /// Role put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub user: String,
    /// Database name put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub database: String,
    /// Name of the environment variable to set.
    #[arg(long, default_value = "DATABASE_URL")]
    pub env_name: String,
    /// Replace the environment variable if it is already set (refused by default).
    #[arg(long)]
    pub force_env: bool,
    #[command(flatten)]
    pub db: DbFlag,
    /// The command to run, after `--`.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<OsString>,
}

// `pgarbor branch ...`
// CONTRACT
#[derive(Subcommand, Debug)]
pub enum BranchCommand {
    /// Create a branch from the default branch, another branch, or a snapshot.
    #[command(after_help = "Examples:\n  pgarbor branch create feature/login\n  pgarbor branch create hotfix --from main --copy-snapshots\n  pgarbor branch create retry --from main --snapshot before-migration")]
    Create(BranchCreateArgs),
    /// List branches (`--all` includes deleted ones that are still retained).
    #[command(after_help = "Examples:\n  pgarbor branch list\n  pgarbor branch list --tree\n  pgarbor branch list --all --space")]
    List(BranchListArgs),
    /// Write a `.pgabranch` handle file.
    #[command(after_help = "Examples:\n  pgarbor branch link feature/login feature-login.pgabranch")]
    Link(BranchLinkArgs),
    /// Check that a `.pgabranch` handle still finds its database and branch.
    #[command(after_help = "Examples:\n  pgarbor branch resolve feature-login.pgabranch")]
    Resolve(BranchResolveArgs),
    /// Run a command with DATABASE_URL pointing at a branch listener.
    #[command(after_help = "Examples:\n  pgarbor branch exec feature/login -- npm test")]
    Exec(BranchExecArgs),
    /// Serve a named branch (same as `serve --branch NAME`).
    #[command(after_help = "Examples:\n  pgarbor branch serve feature/login --port 5433")]
    Serve(BranchServeArgs),
    /// Rename a branch.
    #[command(after_help = "Examples:\n  pgarbor branch rename feature/login feature/auth")]
    Rename(BranchRenameArgs),
    /// Delete a branch; its data is retained for `restore` unless `--purge`.
    #[command(after_help = "Examples:\n  pgarbor branch delete hotfix --yes\n  pgarbor branch delete hotfix --purge --yes")]
    Delete(BranchDeleteArgs),
    /// Reset a branch to a snapshot, another branch, its parent, or its own fork point.
    #[command(after_help = "Examples:\n  pgarbor branch reset feature/login --to-parent --yes\n  pgarbor branch reset feature/login --to-snapshot before-migration --yes")]
    Reset(BranchResetArgs),
    /// Compare two branches and report what differs.
    #[command(after_help = "Examples:\n  pgarbor branch compare main feature/login")]
    Compare(BranchCompareArgs),
    #[command(about = "Show the schema changes of a branch since its fork point (table rows are not compared).", after_help = "Examples:\n  pgarbor branch diff feature/login\n  pgarbor branch diff feature/login --format agent-trace")] Diff(crate::cmd::branch::diff::BranchDiffCliArgs),
    #[command(about = "Apply a branch's row and sequence changes to its parent; refuses if the two conflict.", after_help = "Examples:\n  pgarbor branch apply feature/login")] Apply(BranchApplyArgs),
    #[command(about = "Three-way merge of schema, row, and sequence changes from one branch into another.", after_help = "Examples:\n  pgarbor branch merge feature/login --into main --dry-run\n  pgarbor branch merge feature/login --into main\n  pgarbor branch merge feature/login --into main --theirs")] Merge(crate::cmd::branch::merge::BranchMergeArgs),
    /// Give up a branch's fork point so that compaction can reclaim the pages it holds.
    #[command(after_help = "Examples:\n  pgarbor branch release-fork feature/login")]
    ReleaseFork(BranchReleaseForkArgs),
    /// Copy a branch into its own database file, by an instant reflink clone when possible.
    #[command(after_help = "Examples:\n  pgarbor branch detach feature/login --out feature-login.pga")]
    Detach(BranchDetachArgs),
    /// Copy a branch into its own compacted database file, always by a full copy.
    #[command(after_help = "Examples:\n  pgarbor branch export feature/login --out feature-login.pga")]
    Export(BranchExportArgs),
    /// Create, list and drop named snapshots of a branch.
    #[command(subcommand, after_help = "Examples:\n  pgarbor branch snapshot create main before-migration\n  pgarbor branch snapshot list main\n  pgarbor branch snapshot drop main before-migration")]
    Snapshot(SnapshotCommand),
    /// Bring back a deleted branch that is still retained.
    #[command(after_help = "Examples:\n  pgarbor branch restore feature/login")]
    Restore(BranchRestoreArgs),
    /// Permanently remove all deleted branches that are still retained.
    #[command(after_help = "Examples:\n  pgarbor branch purge")]
    Purge(BranchPurgeArgs),
    /// Change the default branch.
    #[command(after_help = "Examples:\n  pgarbor branch set-default feature/login")]
    SetDefault(BranchSetDefaultArgs),
    /// Protect a branch from deletion and reset.
    #[command(after_help = "Examples:\n  pgarbor branch protect main\n  pgarbor branch protect release --db app.pga")]
    Protect(BranchNameArgs),
    /// Remove protection from a branch so it can be deleted or reset.
    #[command(after_help = "Examples:\n  pgarbor branch unprotect main\n  pgarbor branch unprotect release --db app.pga")]
    Unprotect(BranchNameArgs),
    /// Delete expired branches and purge those past their history window.
    #[command(after_help = "Examples:\n  pgarbor branch sweep\n  pgarbor branch sweep --db app.pga")]
    Sweep(BranchSweepArgs),
    /// Print the connection URL for a branch's listener.
    #[command(after_help = "Examples:\n  pgarbor branch url main\n  pgarbor branch url feature/login --user app --database mydb")]
    Url(BranchUrlArgs),
    /// Map the current git branch to a PGArbor branch name and DATABASE_URL hint.
    #[command(after_help = "Examples:\n  pgarbor branch for-git\n  pgarbor branch for-git --create --from main\n  pgarbor branch for-git --git-branch feat/login --prefix work/ --json")]
    ForGit(crate::cmd::branch::dx::BranchForGitArgs),
}

/// Arguments for branch commands that take only a branch name and `--db`.
#[derive(Args, Debug)]
pub struct BranchNameArgs {
    /// Branch name.
    pub name: String,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Arguments for `pgarbor branch sweep`.
#[derive(Args, Debug)]
pub struct BranchSweepArgs {
    /// Override the current time (Unix milliseconds; for scripts and tests).
    #[arg(long, value_name = "UNIX_MS")]
    pub now: Option<u64>,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Arguments for `pgarbor branch url`.
#[derive(Args, Debug)]
pub struct BranchUrlArgs {
    /// Branch name.
    pub name: String,
    /// Role put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub user: String,
    /// Database name put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub database: String,
    /// Host to use when reporting a stored (non-live) branch port.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchCreateArgs {
    /// Name of the new branch.
    pub name: String,
    /// Source branch (default: the default branch).
    #[arg(long)]
    pub from: Option<String>,
    /// Create from this named snapshot of the source branch.
    #[arg(long, value_name = "LABEL")]
    pub snapshot: Option<String>,
    /// Copy the source branch's named snapshots to the new branch.
    #[arg(long)]
    pub copy_snapshots: bool,
    /// Create from the source branch at this timestamp (with offset) or LSN.
    #[arg(long, value_name = "TIME_OR_LSN", conflicts_with_all = ["snapshot", "copy_snapshots"])]
    pub at: Option<String>,
    /// Allow non-superuser roles to connect to a branch created with --at.
    #[arg(long, requires = "at")]
    pub open_to_roles: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchListArgs {
    /// Include deleted (retained) branches.
    #[arg(long)]
    pub all: bool,
    /// Show the retained and exclusive bytes of each branch.
    #[arg(long)]
    pub space: bool,
    /// Draw the branches as a tree of their parents, instead of the table.
    #[arg(long, conflicts_with = "space")]
    pub tree: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchLinkArgs {
    /// Branch the handle points to.
    pub branch: String,
    /// Handle file to write (conventionally `*.pgabranch`).
    pub handle: PathBuf,
    /// Replace the handle file if it already exists.
    #[arg(long)]
    pub overwrite: bool,
    /// Store an absolute path to the master database in the handle.
    #[arg(long)]
    pub absolute: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
// clap ignores a doc comment on a flattened field, so the shared `--db` text is replaced here.
#[command(mut_arg("db", |a| a.help("Look for the master database here, instead of where the handle says")))]
pub struct BranchResolveArgs {
    /// Handle file to validate.
    pub handle: PathBuf,
    #[command(flatten)]
    pub db: DbFlag,
    /// After finding the master at a new location, rewrite the handle's path hint.
    #[arg(long)]
    pub rewrite_hint: bool,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchExecArgs {
    /// Branch name (omit when --handle is given).
    pub branch: Option<String>,
    #[command(flatten)]
    pub target: BranchTarget,
    /// Role put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub user: String,
    /// Database name put in the connection URL.
    #[arg(long, default_value = "postgres")]
    pub database: String,
    /// Name of the environment variable to set.
    #[arg(long, default_value = "DATABASE_URL")]
    pub env_name: String,
    /// Replace the environment variable if it is already set (refused by default).
    #[arg(long)]
    pub force_env: bool,
    /// Never reuse a running listener of the same database; always start an owned one.
    #[arg(long)]
    pub no_reuse: bool,
    /// The command to run, after `--`.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<OsString>,
}
