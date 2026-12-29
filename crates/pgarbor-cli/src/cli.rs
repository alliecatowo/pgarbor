//! The command line grammar (clap derive). FROZEN: argv is a contract (RFC 001 sections 3 and 10,
//! `contracts/amendments/harness-02-cli-serve-contract.md`). Fully implemented, no lease.
//!
//! ```text
//! pgarbor [--json] [-q] [-v] <command>
//!
//! init|create <FILE> [--branch main] [--page-size N] [--if-not-exists]
//! serve [FILE] [--db FILE] [--branch B] [--handle H] [--host 127.0.0.1] [--port 5432|0] [--socket-dir DIR]
//!       [--auth auto|trust|password|md5|scram-sha-256] [--max-connections N] [--allow-nonloopback]
//!       [--transcript FILE] [--read-only]
//! shell [FILE] [target flags] [--user U] [--database D] [-c SQL] [-f FILE]
//! exec  [FILE] [target flags] (-c SQL | --command-stdin | -f FILE | stdin) [--continue-on-error] [--single-transaction]
//! status|inspect|verify|compact|doctor [FILE]
//! dashboard start [--dir DIR] [--port PORT]
//! version
//! dump [FILE] [target flags] [-o OUT] [--schema-only | --data-only] [--copy]
//! import <INPUT|-> [target flags] [--create] [--continue-on-error] [--single-transaction]
//! branch create <NAME> [--from B] [--snapshot LABEL] [--copy-snapshots]
//! branch list [--all] [--space] | link <BRANCH> <HANDLE> | resolve <HANDLE> | rename <OLD> <NEW>
//! branch delete <NAME> [--purge] [--allow-default] [--yes] | reset <NAME> (--to-snapshot L | --to-branch B | --to-parent) [--yes]
//! branch compare <A> <B> | detach <NAME> --out F [--strategy auto|reflink|copy] | export <NAME> --out F
//! branch exec [NAME] [target flags] [--force-env] -- <COMMAND>...   |  branch serve <NAME> [serve flags]
//! branch snapshot create|list|drop | restore <NAME_OR_ID> | purge | set-default <NAME>
//! ```
//! Database resolution (see `paths.rs`): positional FILE, else `--db`, else `$PGARBOR_DB`, else the
//! master database named by `--handle` / the nearest `.pgabranch`. `clap`'s `env` feature is NOT
//! enabled, so environment fallbacks are done by hand in `paths.rs`.
use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};

// Top-level parser.
// CONTRACT
#[derive(Parser, Debug)]
#[command(name = "pgarbor", version, about = "PGArbor: a single-file, branch-native, PostgreSQL-compatible database", propagate_version = true, after_help = "Examples:\n  pgarbor init app.pga\n  pgarbor shell app.pga\n  pgarbor exec app.pga -c 'select count(*) from users'\n  pgarbor branch create feature/login --from main\n  pgarbor branch list --tree\n  pgarbor serve app.pga --port 5432\n\nEnvironment:\n  PGARBOR_EXTRAS=0  turn off the terminal-only extras: did-you-mean hints for names, caret alignment,\n                    next-step hints and the first-run guide.\n                    Extras print only on a terminal; piped and file output is unchanged either way.")]
pub struct Cli {
    /// Print results as one JSON document on stdout, and errors as one JSON object on stderr.
    #[arg(long, global = true)]
    pub json: bool,
    /// Suppress informational output.
    #[arg(short, long, global = true)]
    pub quiet: bool,
    /// Print more diagnostics on stderr (repeat for even more).
    #[arg(short, long, global = true, action = ArgAction::Count)]
    pub verbose: u8,
    /// When to use color: `auto` only on a terminal (and not with NO_COLOR or TERM=dumb), `always`, or `never`.
    #[arg(long, global = true, value_enum, default_value = "auto", value_name = "WHEN")]
    pub color: crate::style::ColorWhen,
    /// Environment variable holding a 256-bit encryption key (`64` hex chars, optional `hex:`, or `passphrase:<text>`).
    #[arg(long = "key-env", global = true, value_name = "VAR")]
    pub key_env: Option<String>,
    /// File holding a 256-bit encryption key (`32` raw bytes, `64` hex chars, optional `hex:`, or `passphrase:<text>`).
    #[arg(long = "key-file", global = true, value_name = "FILE")]
    pub key_file: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

// Where the database / branch comes from (flags shared by many commands).
// CONTRACT
#[derive(Args, Debug, Clone, Default)]
pub struct TargetFlags {
    /// Master database file (same as the positional FILE where one exists).
    #[arg(long = "db", value_name = "FILE")]
    pub db: Option<PathBuf>,
    /// Branch to bind to (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// A `.pgabranch` handle naming the master database and branch.
    #[arg(long, value_name = "HANDLE")]
    pub handle: Option<PathBuf>,
}

// Just `--db` (branch administration commands name the branch positionally).
// Plain comment on purpose: clap turns `///` on a flattened struct into the help text of every subcommand that flattens it.
// CONTRACT
#[derive(Args, Debug, Clone, Default)]
pub struct DbFlag {
    /// Master database file.
    #[arg(long = "db", value_name = "FILE")]
    pub db: Option<PathBuf>,
}

// Listener options shared by `serve` and `branch serve`.
// CONTRACT
#[derive(Args, Debug, Clone)]
pub struct ServeOpts {
    /// Interface to bind.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// TCP port; 0 picks a free port and prints the real one.
    #[arg(long, default_value_t = 5432)]
    pub port: u16,
    /// Also listen on a Unix socket `<DIR>/.s.PGSQL.<port>` (unix only).
    #[arg(long, value_name = "DIR")]
    pub socket_dir: Option<PathBuf>,
    /// Listener authentication method. Omit when using -c hba_file=FILE.
    #[arg(long, value_enum, default_value_t = AuthArg::Auto)]
    pub auth: AuthArg,
    /// Require a trusted client certificate alongside a password method. Needs -c ssl_ca_file=FILE.
    #[arg(long, value_enum)]
    pub clientcert: Option<ClientCertArg>,
    /// Maximum number of simultaneous sessions.
    #[arg(long, default_value_t = 100)]
    pub max_connections: usize,
    /// Most transactions that may be prepared for two-phase commit at once (PostgreSQL's
    /// max_prepared_transactions); 0 disables PREPARE TRANSACTION.
    #[arg(long, default_value_t = 0)]
    pub max_prepared_transactions: usize,
    /// Server setting as PostgreSQL's `-c name=value` (repeatable): SHOW reports it and every session
    /// starts with it. `max_connections` sets the session limit, `max_prepared_transactions` the two-phase
    /// limit, `listen_addresses` one bind host; these override their dedicated options.
    /// Require TCP encryption with -c ssl=on -c ssl_cert_file=server.crt -c ssl_key_file=server.key.
    /// ssl_min_protocol_version accepts TLSv1.2 (default) or TLSv1.3.
    /// Use -c hba_file=FILE for ordered local, host, hostssl and hostnossl rules.
    /// The first match selects authentication. Unmatched clients are refused.
    #[arg(short = 'c', long = "set", value_name = "NAME=VALUE")]
    pub settings: Vec<String>,
    /// Allow non-loopback `--host` with password or certificate authentication.
    #[arg(long)]
    pub allow_nonloopback: bool,
    /// PEM server TLS certificate chain file (enables TLS with --ssl-key).
    #[arg(long, value_name = "FILE")]
    pub ssl_cert: Option<PathBuf>,
    /// PEM server TLS private key file (enables TLS with --ssl-cert).
    #[arg(long, value_name = "FILE")]
    pub ssl_key: Option<PathBuf>,
    /// PEM CA certificate bundle for optional client-certificate verification.
    #[arg(long, value_name = "FILE")]
    pub ssl_ca: Option<PathBuf>,
    /// Append every wire message of every connection to this JSONL file (diagnostics).
    #[arg(long, value_name = "FILE")]
    pub transcript: Option<PathBuf>,
    /// Open the database read-only (shared lock; every write fails with 25006).
    #[arg(long)]
    pub read_only: bool,
    /// Do not write the `<db>.serve.json` discovery file and control socket.
    #[arg(long)]
    pub no_registry: bool,
    /// Default `statement_timeout` for every session (PG duration syntax, e.g. `30s`).
    #[arg(long, value_name = "DURATION")]
    pub statement_timeout: Option<String>,
    /// Bind a PGArbor streaming replication listener on `HOST:PORT` (port 0 picks a free port).
    #[arg(long, value_name = "HOST:PORT")]
    pub replication_listen: Option<String>,
    /// Synchronous replication ack mode for `--replication-listen`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub replication_sync: Option<ReplicationSyncArg>,
    /// Timeout (ms) when waiting for synchronous standby flush acknowledgment.
    #[arg(long, default_value_t = 5000, value_name = "N")]
    pub replication_sync_timeout_ms: u64,
    /// Route connections to branches via `database@branch` or `-c pgarbor.branch=NAME`.
    #[arg(long)]
    pub branch_routing: bool,
    /// Auto-create missing routed branches from the served branch (implies --branch-routing).
    #[arg(long)]
    pub auto_branch: bool,
    /// TOML dynamic PII masking policy file (fallback: PGARBOR_MASKING_CONFIG).
    #[arg(long = "masking-config", value_name = "FILE")]
    pub masking_config: Option<PathBuf>,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicationSyncArg {
    /// Acknowledge commits immediately after local durability.
    Off,
    /// Wait for at least one standby flush acknowledgment.
    On,
    /// Wait for at least one standby write/flush acknowledgment.
    #[value(name = "remote_write")]
    RemoteWrite,
    /// Wait for at least one standby apply/flush acknowledgment.
    #[value(name = "remote_apply")]
    RemoteApply,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthArg {
    /// Passwords for roles that have one; otherwise trust local connections only.
    Auto,
    /// Accept every connection without a password.
    Trust,
    /// Cleartext password.
    Password,
    /// MD5 password challenge.
    Md5,
    /// SCRAM-SHA-256 password exchange.
    #[value(name = "scram-sha-256")] ScramSha256,
    /// Require a trusted certificate matching the login role instead of a password.
    Cert,
    /// Verify a bearer JWT/OIDC token (configured via PGARBOR_OIDC_* environment variables).
    #[value(name = "oidc")] Oidc,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientCertArg {
    /// Verify the client certificate chain.
    VerifyCa,
    /// Also match the certificate subject common name to the login role.
    VerifyFull,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelArg {
    /// Check only the file header (superblocks).
    None,
    /// Check the header and the root page of the branch directory.
    Roots,
    /// Check every page in use.
    Full,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyArg {
    /// Reflink clone, falling back to a copy.
    Auto,
    /// Require a filesystem reflink clone.
    Reflink,
    /// Streaming copy.
    Copy,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatArg {
    /// Aligned text table.
    Table,
    /// Comma-separated values.
    Csv,
    /// JSON.
    Json,
}

// Every command. Plain comment on purpose: clap would use `///` here as a description of `pgarbor` itself.
// CONTRACT
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Create a new database file.
    #[command(visible_alias = "create", after_help = "Examples:\n  pgarbor init app.pga\n  pgarbor init app.pga --branch main --page-size 16384\n  pgarbor init app.pga --if-not-exists")]
    Init(InitArgs),
    /// Serve a branch over the PostgreSQL wire protocol.
    #[command(after_help = "Examples:\n  pgarbor serve app.pga\n  pgarbor serve app.pga --branch feature/login --port 5433\n  pgarbor serve app.pga --read-only --host 127.0.0.1 --port 0")]
    Serve(ServeArgs),
    /// Open an interactive SQL shell (like psql) on a database file.
    #[command(after_help = "Examples:\n  pgarbor shell app.pga\n  pgarbor shell app.pga --branch feature/login\n  pgarbor shell app.pga -c 'select * from users limit 5'\n  pgarbor shell app.pga -f migrate.sql")]
    Shell(ShellArgs),
    /// Run SQL from -c, -f or stdin and print results.
    #[command(after_help = "Examples:\n  pgarbor exec app.pga -c 'select now()'\n  pgarbor exec app.pga -f seed.sql --single-transaction\n  pgarbor exec app.pga --continue-on-error -f seed.sql")]
    Exec(ExecArgs),
    /// Show a one-screen summary of a database file.
    #[command(after_help = "Examples:\n  pgarbor status app.pga\n  pgarbor status app.pga --watch\n  pgarbor status app.pga --watch=1\n  pgarbor --json status app.pga")]
    Status(StatusArgs),
    /// Report the structure and space use of a database file in detail.
    #[command(after_help = "Examples:\n  pgarbor inspect app.pga\n  pgarbor --json inspect app.pga")]
    Inspect(InspectArgs),
    /// Check a database file for damage (checksums and structure).
    #[command(after_help = "Examples:\n  pgarbor verify app.pga\n  pgarbor verify --json app.pga")]
    Verify(VerifyArgs),
    /// Shrink a database file by rewriting it without unused pages.
    #[command(after_help = "Examples:\n  pgarbor compact app.pga")]
    Compact(CompactArgs),
    /// Find and explain problems with a database file or its environment.
    #[command(after_help = "Examples:\n  pgarbor doctor app.pga\n  pgarbor doctor app.pga --fix\n  pgarbor doctor app.pga --fix --compact")]
    Doctor(DoctorArgs),
    /// Manage the local git post-checkout hook for automatic branch switching.
    #[command(name = "git-hook", subcommand, after_help = "Examples:\n  pgarbor git-hook install\n  pgarbor git-hook install --db app.pga --dry-run\n  pgarbor git-hook status\n  pgarbor git-hook uninstall")]
    GitHook(GitHookCommand),
    /// Check SQL statements against safety, access, and estimated-row policies.
    #[command(subcommand, after_help = "Examples:\n  pgarbor guard check 'DELETE FROM users' --block-unbounded-dml\n  pgarbor guard check query.sql --policy guard.toml --db app.pga")]
    Guard(GuardCommand),
    /// Analyze a database read-only and emit SQL recommendations for schema, indexes, and bloat.
    #[command(after_help = "Examples:\n  pgarbor advisor app.pga\n  pgarbor advisor app.pga --branch main --json")]
    Advisor(AdvisorArgs),
    /// Manage the local web console.
    #[command(subcommand, after_help = "Examples:\n  pgarbor dashboard start")]
    Dashboard(DashboardCommand),
    /// Print version and build information.
    #[command(after_help = "Examples:\n  pgarbor version\n  pgarbor --json version")]
    Version,
    /// Serve a database over MCP (Model Context Protocol 2025-11-25) on stdio JSON-RPC.
    #[command(after_help = "Examples:\n  pgarbor mcp app.pga\n  pgarbor mcp app.pga --branch main --read-only\n  pgarbor mcp app.pga --create\n  pgarbor mcp app.pga --protect staging --audit-log mcp.jsonl\n  pgarbor mcp app.pga --setup claude")]
    Mcp(McpArgs),
    /// Write a plain-SQL dump of one branch.
    #[command(after_help = "Examples:\n  pgarbor dump app.pga -o backup.sql\n  pgarbor dump app.pga --branch feature/login --schema-only -o schema.sql\n  pgarbor dump app.pga --copy -o data.sql")]
    Dump(DumpArgs),
    /// Run a SQL dump or script into a branch.
    #[command(after_help = "Examples:\n  pgarbor import backup.sql --db app.pga --create\n  pgarbor import seed.sql --db app.pga --branch feature/login --single-transaction")]
    Import(ImportArgs),
    /// Create a full or incremental physical backup of a database file.
    #[command(after_help = "Examples:\n  pgarbor backup app.pga -o app.pgbak\n  pgarbor backup app.pga --incremental-from base.pgbak -o inc1.pgbak")]
    Backup(crate::cmd::backup::BackupArgs),
    /// Restore a database file from full/incremental backups and optional archive segments.
    #[command(after_help = "Examples:\n  pgarbor restore --from app.pgbak -o restored.pga\n  pgarbor restore --from app.pgbak --archive-dir arcs -o pitr.pga")]
    Restore(crate::cmd::restore::RestoreArgs),
    /// Manage `.pgarc` archive segments.
    #[command(after_help = "Examples:\n  pgarbor archive app.pga --dir arcs\n  pgarbor archive app.pga --dir arcs --prev arcs/seg-0001.pgarc")]
    Archive(crate::cmd::archive::ArchiveArgs),
    /// Run a read-only streaming standby follower against a PGArbor primary.
    #[command(after_help = "Examples:\n  pgarbor standby --primary pgarbor-repl://127.0.0.1:5439 --data standby.pga --port 5433")]
    Standby(crate::cmd::standby::StandbyArgs),
    /// Promote a streaming standby to a writable primary.
    #[command(after_help = "Examples:\n  pgarbor promote standby.pga\n  pgarbor promote --data standby.pga --no-verify")]
    Promote(crate::cmd::promote::PromoteArgs),
    /// Stream immutable CoW page snapshots to an object store, verify, inspect, or restore.
    #[command(after_help = "Examples:\n  pgarbor replicate app.pga --target store --once\n  pgarbor replicate app.pga --target store --interval 1000\n  pgarbor replicate verify --target store\n  pgarbor replicate restore --target store --to out.pga\n  pgarbor replicate status --target store")]
    Replicate(crate::cmd::replicate::ReplicateArgs),
    /// Run a command with DATABASE_URL pointing at an expiring branch.
    #[command(after_help = "Examples:\n  pgarbor run --ephemeral -- npm test\n  pgarbor run --branch pr-42 --from main --expires 2d -- pytest")]
    Run(RunArgs),
    /// Show recorded commit timestamps and LSNs of a branch.
    #[command(after_help = "Examples:\n  pgarbor history main\n  pgarbor history feature/login --db app.pga")]
    History(HistoryArgs),
    /// Rewind a branch to an earlier timestamp (with offset) or LSN, saving the old head as a branch.
    #[command(after_help = "Examples:\n  pgarbor rewind app.pga --to 2026-12-28T12:00:00Z --confirm\n  pgarbor rewind app.pga --branch main --to 0/2 --undo-name pre-rewind --confirm")]
    Rewind(crate::cmd::bisect::RewindArgs),
    /// Binary-search canonical commit history to find the first commit where a SQL check fails.
    #[command(after_help = "Examples:\n  pgarbor bisect app.pga --sql 'SELECT count(*) > 0 FROM users'\n  pgarbor bisect app.pga --branch main --sql 'SELECT ok FROM checks' --expect true")]
    Bisect(crate::cmd::bisect::BisectArgs),
    /// Create, list, compare, reset, copy and delete branches.
    #[command(subcommand, after_help = "Examples:\n  pgarbor branch list\n  pgarbor branch create feature/login --from main\n  pgarbor branch compare main feature/login")]
    Branch(BranchCommand),
    /// Print a connection URL or open a branch in a SQL client or dashboard.
    #[command(after_help = "Examples:\n  pgarbor open\n  pgarbor open psql --branch main\n  pgarbor open tableplus --db app.pga --print\n  pgarbor open dashboard --db app.pga --print")]
    Open(OpenArgs),
    /// Print a shell completion script for pgarbor on stdout. Branch names (after -b/--branch) and
    /// .pga files (after --db) complete from the database and folder.
    #[command(after_help = "Examples:\n  pgarbor completions zsh\n  pgarbor completions fish")]
    Completions(CompletionsArgs),
    /// Print the top-level man page, or write one page per command into a directory.
    #[command(after_help = "Examples:\n  pgarbor man\n  pgarbor man --out-dir man")]
    Man(ManArgs),
    /// Candidates for shell completion scripts: branch names or `.pga` files (internal).
    #[command(name = "complete-values", hide = true, after_help = "Examples:\n  pgarbor complete-values branches --db app.pga\n  pgarbor complete-values files")]
    Complete(CompleteArgs),
    /// Analyze, dry-run on an ephemeral branch, and diff SQL migrations.
    #[command(subcommand, after_help = "Examples:\n  pgarbor migrate check migration.sql --db app.pga\n  pgarbor migrate check migration.sql --db app.pga --branch main --strict")]
    Migrate(MigrateCommand),
    /// Emit runnable PostgreSQL DDL for schema differences between branches or snapshots.
    #[command(name = "diff-sql", after_help = "Examples:\n  pgarbor diff-sql feature/login --db app.pga\n  pgarbor diff-sql feature/login --against main --db app.pga\n  pgarbor diff-sql feature/login --snapshot before-migration --db app.pga")]
    DiffSql(DiffSqlArgs),
    /// Compare EXPLAIN plans for SQL statements across two branches.
    #[command(name = "plan-diff", after_help = "Examples:\n  pgarbor plan-diff main feature/idx --sql 'SELECT 1' --db app.pga\n  pgarbor plan-diff main feature/idx --sql queries.sql --db app.pga --analyze")]
    PlanDiff(PlanDiffArgs),
    #[command(about = "Pull schema and rows from a PostgreSQL server or restore from an OCI registry into a `.pga` file with optional PII masking.", after_help = "Examples:\n  pgarbor pull --from postgres://postgres@127.0.0.1:5432/postgres --out dev.pga\n  pgarbor pull --from oci://127.0.0.1:5000/pgarbor/app:dev --out dev.pga --verify")] Pull(PullArgs),
    #[command(about = "Push a database snapshot to an OCI Distribution registry (`oci://...`).", after_help = "Examples:\n  pgarbor push app.pga --to oci://127.0.0.1:5000/pgarbor/app:dev\n  pgarbor push app.pga --to oci://127.0.0.1:5000/pgarbor/app:dev --mask mask.toml --verify")] Push(PushArgs),
    #[command(about = "Pack, unpack, inspect, and emit OCI manifests for portable `.pgabundle` archives.", subcommand, after_help = "Examples:\n  pgarbor bundle pack app.pga -o app.pgabundle\n  pgarbor bundle inspect app.pgabundle\n  pgarbor bundle unpack app.pgabundle -o restored.pga --verify\n  pgarbor bundle oci-manifest app.pgabundle --ref ghcr.io/acme/app:dev")] Bundle(BundleCommand),
    #[command(about = "Show a live terminal monitor of a database file, its active server, and branch tree.", after_help = "Examples:\n  pgarbor top app.pga\n  pgarbor top app.pga --interval-ms 500 --once")] Top(TopArgs),
    #[command(about = "Declaratively apply and validate schema files.", subcommand, after_help = "Examples:\n  pgarbor schema apply app.pga --file schema.sql\n  pgarbor schema apply --db app.pga --file schema.sql --dry-run")] Schema(crate::cmd::schema::SchemaCommand),
    #[command(about = "Inspect or rotate encryption keys on a database file.", subcommand, after_help = "Examples:\n  pgarbor key status app.pga\n  pgarbor key rotate app.pga --key-file old.key --new-key-file new.key")] Key(crate::cmd::key::KeyCommand),
    #[command(about = "Run the SQL Language Server (LSP) over stdio.", after_help = "Examples:\n  pgarbor lsp\n  pgarbor lsp app.pga\n  pgarbor lsp --db app.pga --branch main")] Lsp(LspArgs),
    #[command(name = "pg-tar", about = "Export or verify pg_basebackup-compatible tar archives with backup_manifest v2.", subcommand, after_help = "Examples:\n  pgarbor pg-tar export app.pga backup.tar\n  pgarbor pg-tar verify backup.tar")] PgTar(crate::cmd::backup_bridge::PgTarCommand),
    #[command(about = "Record or replay portable JSONL Time-Capsule SQL workloads.", subcommand, after_help = "Examples:\n  pgarbor capsule record app.pga -c 'SELECT 1' -o cap.jsonl\n  pgarbor capsule replay cap.jsonl --db app.pga")] Capsule(crate::cmd::capsule::CapsuleCommand),
    #[command(about = "Run a SQL script against a disposable CoW branch and compare outcomes.", after_help = "Examples:\n  pgarbor shadow app.pga -c 'SELECT 1'\n  pgarbor shadow app.pga -f queries.sql --json")] Shadow(crate::cmd::shadow::ShadowArgs),
}

#[derive(Subcommand, Debug)]
pub enum DashboardCommand {
    /// Start the loopback console. First launch uses npm to build the embedded UI.
    #[command(after_help = "Examples:\n  pgarbor dashboard start --dir ./data --port 8080")]
    Start {
        /// Trusted directory containing .pga files (default: PGARBOR_DIR or current directory).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Loopback port (0 selects a free port).
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
}

// Internal: called by the completion scripts. Prints one candidate per line and never fails.
#[derive(Args, Debug)]
pub struct CompleteArgs {
    /// What to list.
    #[arg(value_enum)]
    pub kind: CompleteKind,
    /// Database file to read branch names from (default: the one found from this folder).
    #[arg(long = "db", value_name = "FILE")]
    pub db: Option<PathBuf>,
    /// The text typed so far: a path for `files`.
    #[arg(default_value = "", allow_hyphen_values = true)]
    pub prefix: String,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteKind {
    /// Branch names of a database.
    Branches,
    /// Folders and `.pga` files.
    Files,
}

// CONTRACT (amendment: contracts/amendments/cli-completions-man.md)
#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// Shell the script is for.
    #[arg(value_enum)]
    pub shell: ShellName,
}

// CONTRACT (amendment: contracts/amendments/cli-completions-man.md)
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellName {
    /// Bourne Again shell.
    Bash,
    /// Z shell.
    Zsh,
    /// Friendly interactive shell.
    Fish,
    /// PowerShell.
    #[value(name = "powershell")]
    PowerShell,
}

// CONTRACT (amendment: contracts/amendments/cli-completions-man.md)
#[derive(Args, Debug)]
pub struct ManArgs {
    /// Write one page per command (pgarbor.1, pgarbor-branch.1, ...) into DIR instead of printing.
    #[arg(long, value_name = "DIR")]
    pub out_dir: Option<PathBuf>,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct InitArgs {
    /// Database file to create.
    pub file: PathBuf,
    /// Name of the first branch.
    #[arg(long, default_value = "main")]
    pub branch: String,
    /// Page size in bytes (power of two, 4096..=65536).
    #[arg(long, value_name = "BYTES")]
    pub page_size: Option<u32>,
    /// Succeed (exit 0) if the file already is a valid PGArbor database.
    #[arg(long)]
    pub if_not_exists: bool,
    /// Create an encrypted database file (requires --key-env or --key-file).
    #[arg(long)]
    pub encrypt: bool,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct ServeArgs {
    /// Database file to serve (may be given with --db or --handle instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub target: TargetFlags,
    #[command(flatten)]
    pub opts: ServeOpts,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct ShellArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub target: TargetFlags,
    /// Role to run the session as.
    #[arg(short = 'U', long, default_value = "postgres")]
    pub user: String,
    /// Database name the session reports.
    #[arg(short = 'd', long, default_value = "postgres")]
    pub database: String,
    /// Run this SQL and exit (like psql -c). Repeat it, and mix it with -f, to run several in order.
    #[arg(short = 'c', long = "command", value_name = "SQL", action = ArgAction::Append)]
    pub command: Vec<String>,
    /// Run this script file and exit (like psql -f; `-` is standard input). Repeatable, in order.
    #[arg(short = 'f', long = "file", alias = "script", value_name = "FILE", action = ArgAction::Append)]
    pub script: Vec<PathBuf>,
    /// The -c and -f actions in the order they were typed (set by the parser, not by a flag).
    #[arg(skip)]
    pub sources: Vec<ShellSource>,
    /// Run the -c and -f actions in one transaction (psql -1).
    #[arg(short = '1', long = "single-transaction")]
    pub single_transaction: bool,
    /// Set a psql variable before the run (psql -v NAME=VALUE). psql's `-v` is `--set` here: the
    /// global `-v` (--verbose) keeps that letter.
    #[arg(long = "set", visible_alias = "variable", value_name = "NAME=VALUE", action = ArgAction::Append)]
    pub variables: Vec<String>,
    /// Do not read the startup file (psql -X).
    #[arg(short = 'X', long = "no-psqlrc")]
    pub no_psqlrc: bool,
    /// Unaligned table output (psql -A).
    #[arg(short = 'A', long = "no-align")]
    pub no_align: bool,
    /// CSV output (psql --csv).
    #[arg(long)]
    pub csv: bool,
    /// Print rows only (psql -t).
    #[arg(short = 't', long = "tuples-only")]
    pub tuples_only: bool,
    /// Expanded output (psql -x).
    #[arg(short = 'x', long = "expanded")]
    pub expanded: bool,
    /// Field separator for unaligned output (psql -F).
    #[arg(short = 'F', long = "field-separator", value_name = "STRING")]
    pub field_separator: Option<String>,
    /// Record separator for unaligned output (psql -R).
    #[arg(short = 'R', long = "record-separator", value_name = "STRING")]
    pub record_separator: Option<String>,
    /// Field separator is a zero byte (psql -z).
    #[arg(short = 'z', long = "field-separator-zero")]
    pub field_separator_zero: bool,
    /// Record separator is a zero byte (psql -0).
    #[arg(short = '0', long = "record-separator-zero")]
    pub record_separator_zero: bool,
    /// Set a printing option, as \pset does (psql -P VAR[=ARG]).
    #[arg(short = 'P', long = "pset", value_name = "VAR[=ARG]", action = ArgAction::Append)]
    pub pset: Vec<String>,
    /// HTML table output (psql -H). Not supported yet.
    #[arg(short = 'H', long = "html")]
    pub html: bool,
    /// HTML table attributes (psql -T). Used only with -H.
    #[arg(short = 'T', long = "table-attr", value_name = "TEXT")]
    pub table_attr: Option<String>,
    /// Print each query before it is sent (psql -e).
    #[arg(short = 'e', long = "echo-queries")]
    pub echo_queries: bool,
    /// Print the queries that internal commands send (psql -E).
    #[arg(short = 'E', long = "echo-hidden")]
    pub echo_hidden: bool,
    /// Print every line of the input as it is read (psql -a).
    #[arg(short = 'a', long = "echo-all")]
    pub echo_all: bool,
    /// Print a failed command before its error (psql -b).
    #[arg(long = "echo-errors")]
    pub echo_errors: bool,
    /// Confirm each query before it is sent (psql -s).
    #[arg(short = 's', long = "single-step")]
    pub single_step: bool,
    /// A newline ends a statement (psql -S).
    #[arg(short = 'S', long = "single-line")]
    pub single_line: bool,
    /// Send query output to this file or pipe (psql -o).
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Send the session log to this file (psql -L).
    #[arg(short = 'L', long = "log-file", value_name = "FILE")]
    pub log_file: Option<PathBuf>,
    /// Do not use the line editor (psql -n).
    #[arg(short = 'n', long = "no-readline")]
    pub no_readline: bool,
    /// List the databases, then exit (psql -l).
    #[arg(short = 'l', long = "list")]
    pub list: bool,
    /// Open the database read-only.
    #[arg(long)]
    pub read_only: bool,
}

/// One action from `-c` or `-f`, kept in the order the command line gave them.
#[derive(Clone, Debug)]
pub enum ShellSource {
    Command(String),
    File(PathBuf),
}

// CONTRACT
#[derive(Args, Debug)]
pub struct ExecArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub target: TargetFlags,
    /// Role to run the session as.
    #[arg(long, default_value = "postgres")]
    pub user: String,
    /// Database name the session reports.
    #[arg(long, default_value = "postgres")]
    pub database: String,
    /// SQL to run (like psql -c).
    #[arg(short = 'c', long, value_name = "SQL")]
    pub command: Option<String>,
    /// Read stdin as one SQL command string, with the same transaction semantics as -c.
    #[arg(long, conflicts_with_all = ["command", "script"])]
    pub command_stdin: bool,
    /// Script file to run (like psql -f).
    #[arg(short = 'f', long, value_name = "FILE")]
    pub script: Option<PathBuf>,
    /// Keep going after an error (exit status is still 1 at the end).
    #[arg(long)]
    pub continue_on_error: bool,
    /// Wrap the whole script in BEGIN/COMMIT.
    #[arg(long)]
    pub single_transaction: bool,
    /// Output format of results.
    #[arg(long, value_enum, default_value_t = FormatArg::Table)]
    pub format: FormatArg,
    /// Open the database read-only.
    #[arg(long)]
    pub read_only: bool,
    /// Run again every SECONDS until Ctrl-C (like psql's \watch). Failed runs do not stop it.
    #[arg(long, value_name = "SECONDS")]
    pub watch: Option<f64>,
}

/// Arguments for `pgarbor doctor`.
#[derive(Args, Debug)]
pub struct DoctorArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Safely remove unlocked temporary files and dead-PID lock or registry metadata.
    #[arg(long)]
    pub fix: bool,
    /// With --fix, compact the database file when reclaimable space exceeds 25% of file size.
    #[arg(long, requires = "fix")]
    pub compact: bool,
}

/// Subcommands for `pgarbor git-hook`.
#[derive(Subcommand, Debug)]
pub enum GitHookCommand {
    /// Install an idempotent post-checkout hook that switches PGArbor branches on git checkout.
    #[command(after_help = "Examples:\n  pgarbor git-hook install\n  pgarbor git-hook install --db app.pga --dry-run")]
    Install {
        /// Optional database file passed as `--db` to `pgarbor branch for-git`.
        #[arg(long = "db", value_name = "FILE")]
        db: Option<PathBuf>,
        /// Show what would change without modifying the hook file.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the PGArbor block from the post-checkout hook while preserving user commands.
    #[command(after_help = "Examples:\n  pgarbor git-hook uninstall\n  pgarbor git-hook uninstall --dry-run")]
    Uninstall {
        /// Show what would change without modifying the hook file.
        #[arg(long)]
        dry_run: bool,
    },
    /// Report whether the PGArbor post-checkout hook is installed.
    #[command(after_help = "Examples:\n  pgarbor git-hook status\n  pgarbor --json git-hook status")]
    Status,
}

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

// `--db` + `--handle` for commands whose branch is positional.
// CONTRACT
#[derive(Args, Debug, Clone, Default)]
pub struct BranchTarget {
    /// Master database file.
    #[arg(long = "db", value_name = "FILE")]
    pub db: Option<PathBuf>,
    /// A `.pgabranch` handle naming the master database and branch.
    #[arg(long, value_name = "HANDLE")]
    pub handle: Option<PathBuf>,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchServeArgs {
    /// Branch to serve (omit when --handle is given).
    pub branch: Option<String>,
    #[command(flatten)]
    pub target: BranchTarget,
    #[command(flatten)]
    pub opts: ServeOpts,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchRenameArgs {
    /// Current branch name.
    pub old: String,
    /// New branch name.
    pub new: String,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchDeleteArgs {
    /// Branch to delete.
    pub name: String,
    /// Do not retain the data for `restore` (space is reclaimed by `compact`).
    #[arg(long)]
    pub purge: bool,
    /// Delete the default branch (not supported yet).
    #[arg(long)]
    pub allow_default: bool,
    /// Also end sessions currently using the branch.
    #[arg(long)]
    pub force: bool,
    /// Do not ask for confirmation (required when stdin is not a terminal).
    #[arg(short = 'y', long)]
    pub yes: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchResetArgs {
    /// Branch to reset.
    pub name: String,
    /// Reset to this named snapshot of the branch.
    #[arg(long, value_name = "LABEL")]
    pub to_snapshot: Option<String>,
    /// Reset to the head of this branch.
    #[arg(long, value_name = "BRANCH")]
    pub to_branch: Option<String>,
    /// Reset to the head of the parent branch.
    #[arg(long)]
    pub to_parent: bool,
    /// Undo this branch's own changes: go back to the state it was forked from.
    #[arg(long)]
    pub to_fork: bool,
    /// Reset to this past timestamp (with offset) or LSN (preserves old head as an undo branch).
    #[arg(long, value_name = "TIME_OR_LSN")]
    pub at: Option<String>,
    /// Confirm a destructive --at reset.
    #[arg(long)]
    pub confirm: bool,
    /// Name for the undo branch created by --at (default: `<NAME>-undo-<TIMESTAMP>`).
    #[arg(long, value_name = "NAME", requires = "at")]
    pub undo_name: Option<String>,
    /// Save the current head under this snapshot label first.
    #[arg(long, value_name = "LABEL")]
    pub recovery_snapshot: Option<String>,
    /// Also end sessions currently using the branch.
    #[arg(long)]
    pub force: bool,
    /// Do not ask for confirmation (required when stdin is not a terminal).
    #[arg(short = 'y', long)]
    pub yes: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

#[derive(Args, Debug)]
pub struct BranchApplyArgs {
    /// Branch whose changes are applied to the branch it was forked from.
    pub name: String,
    /// Check the changes against the parent and roll them back.
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchDiffArgs {
    /// Branch whose schema changes to show.
    pub name: String,
    /// Compare with the head of this branch instead of the fork point.
    #[arg(long, value_name = "BRANCH", conflicts_with = "snapshot")]
    pub against: Option<String>,
    /// Compare with this named snapshot of the branch instead of the fork point.
    #[arg(long, value_name = "LABEL")]
    pub snapshot: Option<String>,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchCompareArgs {
    /// First branch.
    pub a: String,
    /// Second branch.
    pub b: String,
    /// Stop counting after this many differing keys.
    #[arg(long, default_value_t = 10_000_000)]
    pub max_differences: u64,
    /// Example differing keys to keep per table or index.
    #[arg(long, default_value_t = 5)]
    pub samples: usize,
    /// Do not count shared and exclusive pages (faster on large files).
    #[arg(long)]
    pub no_pages: bool,
    /// Report what each branch changed since one was forked from the other.
    #[arg(long, conflicts_with = "no_pages")]
    pub since_fork: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchReleaseForkArgs {
    /// Branch whose retained fork point to release.
    pub name: String,
    /// Do not ask for confirmation (required when stdin is not a terminal).
    #[arg(short = 'y', long)]
    pub yes: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchDetachArgs {
    /// Branch to copy into the new file.
    pub name: String,
    /// Write the new database file here.
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
    /// How to produce the new file.
    #[arg(long, value_enum, default_value_t = StrategyArg::Auto)]
    pub strategy: StrategyArg,
    /// Branch name inside the new file.
    #[arg(long, default_value = "main")]
    pub target_name: String,
    /// Also carry over the branch's named snapshots.
    #[arg(long)]
    pub include_snapshots: bool,
    /// Replace the output file if it already exists.
    #[arg(long)]
    pub overwrite: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchExportArgs {
    /// Branch to export.
    pub name: String,
    /// Write the new database file here.
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
    /// Branch name inside the new file.
    #[arg(long, default_value = "main")]
    pub target_name: String,
    /// Also carry over the branch's named snapshots.
    #[arg(long)]
    pub include_snapshots: bool,
    /// Replace the output file if it already exists.
    #[arg(long)]
    pub overwrite: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// `pgarbor branch snapshot ...`
// CONTRACT
#[derive(Subcommand, Debug)]
pub enum SnapshotCommand {
    /// Record a named snapshot of a branch's current state.
    #[command(after_help = "Examples:\n  pgarbor branch snapshot create main before-migration")]
    Create { #[doc = "Branch to take the snapshot of."] branch: String, #[doc = "Snapshot name."] label: String, #[command(flatten)] db: DbFlag },
    /// List the named snapshots of a branch.
    #[command(after_help = "Examples:\n  pgarbor branch snapshot list main")]
    List { #[doc = "Branch whose snapshots to list."] branch: String, #[command(flatten)] db: DbFlag },
    /// Remove a named snapshot of a branch.
    #[command(after_help = "Examples:\n  pgarbor branch snapshot drop main before-migration")]
    Drop { #[doc = "Branch that has the snapshot."] branch: String, #[doc = "Snapshot name."] label: String, #[command(flatten)] db: DbFlag },
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchRestoreArgs {
    /// Name or id of the deleted branch.
    pub name_or_id: String,
    /// Restore under this name instead of the old one.
    #[arg(long)]
    pub as_name: Option<String>,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchPurgeArgs {
    /// Do not ask for confirmation (required when stdin is not a terminal).
    #[arg(short = 'y', long)]
    pub yes: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

// CONTRACT
#[derive(Args, Debug)]
pub struct BranchSetDefaultArgs {
    /// Branch to make the default.
    pub name: String,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Arguments for `pgarbor push`.
#[derive(Args, Debug)]
pub struct PushArgs {
    /// Database file to push (may be given with --db or $PGARBOR_DB instead).
    #[arg(value_name = "DB")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Destination OCI reference (`oci://<host>[:<port>]/<repo>[:<tag>]`).
    #[arg(long = "to", value_name = "OCI_URI")]
    pub to: String,
    /// Custom OCI registry endpoint URL (fallback: PGARBOR_OCI_ENDPOINT).
    #[arg(long = "endpoint", value_name = "URL")]
    pub endpoint: Option<String>,
    /// TOML file containing deterministic PII masking rules under `[mask]`.
    #[arg(long = "mask", value_name = "RULES.toml")]
    pub mask: Option<PathBuf>,
    /// Verify all segments and page blobs in the registry after pushing.
    #[arg(long)]
    pub verify: bool,
    /// Per-operation HTTP timeout in seconds.
    #[arg(long = "timeout-secs", value_name = "N")]
    pub timeout_secs: Option<u64>,
    /// Maximum retries for HTTP 5xx and retryable transport errors.
    #[arg(long = "max-retries", value_name = "N")]
    pub max_retries: Option<usize>,
}

/// Arguments for `pgarbor pull`.
#[derive(Args, Debug)]
pub struct PullArgs {
    /// Source PostgreSQL URL (`postgres://...`) or OCI reference (`oci://...`).
    #[arg(long = "from", value_name = "URL")]
    pub from: String,
    /// Destination `.pga` database file to create.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub out: PathBuf,
    /// TOML file containing deterministic PII masking rules under `[mask]`.
    #[arg(long = "mask", value_name = "RULES.toml")]
    pub mask: Option<PathBuf>,
    /// Maximum number of rows to copy from each table (`postgres://` only).
    #[arg(long = "sample-rows", value_name = "N")]
    pub sample_rows: Option<u64>,
    /// Only pull the named `public` table (repeatable; `postgres://` only).
    #[arg(long = "table", value_name = "TABLE", action = ArgAction::Append)]
    pub tables: Vec<String>,
    /// Branch name to create inside the output database file (`postgres://` only).
    #[arg(short = 'b', long = "branch", default_value = "main", value_name = "NAME")]
    pub branch: String,
    /// Custom OCI registry endpoint URL (`oci://` only; fallback: PGARBOR_OCI_ENDPOINT).
    #[arg(long = "endpoint", value_name = "URL")]
    pub endpoint: Option<String>,
    /// Verify all segments and page blobs in the registry before restoring (`oci://` only).
    #[arg(long)]
    pub verify: bool,
    /// Per-operation HTTP timeout in seconds (`oci://` only).
    #[arg(long = "timeout-secs", value_name = "N")]
    pub timeout_secs: Option<u64>,
    /// Maximum retries for HTTP 5xx and retryable transport errors (`oci://` only).
    #[arg(long = "max-retries", value_name = "N")]
    pub max_retries: Option<usize>,
    /// Overwrite the output file if it already exists.
    #[arg(long)]
    pub force: bool,
}

/// Subcommands for `pgarbor bundle`.
#[derive(Subcommand, Debug)]
pub enum BundleCommand {
    /// Pack a `.pga` database (or a single branch) into a `.pgabundle` archive.
    #[command(after_help = "Examples:\n  pgarbor bundle pack app.pga -o app.pgabundle\n  pgarbor bundle pack app.pga -o seed.pgabundle --branch main --description 'dev seed'")]
    Pack(BundlePackArgs),
    /// Verify SHA-256 integrity and atomically unpack a `.pgabundle` archive to a `.pga` file.
    #[command(after_help = "Examples:\n  pgarbor bundle unpack app.pgabundle -o app.pga\n  pgarbor bundle unpack app.pgabundle -o app.pga --verify --force")]
    Unpack(BundleUnpackArgs),
    /// Display manifest metadata, branches, table row counts, size, and SHA-256 without extracting.
    #[command(after_help = "Examples:\n  pgarbor bundle inspect app.pgabundle\n  pgarbor --json bundle inspect app.pgabundle")]
    Inspect(BundleInspectArgs),
    /// Emit an OCI Image Manifest v1 JSON referencing a `.pgabundle` blob and `oras` commands.
    #[command(name = "oci-manifest", after_help = "Examples:\n  pgarbor bundle oci-manifest app.pgabundle --ref ghcr.io/acme/app:dev")]
    OciManifest(BundleOciManifestArgs),
}

/// Arguments for `pgarbor bundle pack`.
#[derive(Args, Debug)]
pub struct BundlePackArgs {
    /// Source `.pga` database file to pack.
    #[arg(value_name = "DB")] pub db: PathBuf,
    /// Output `.pgabundle` archive path.
    #[arg(short = 'o', long = "out", value_name = "OUT")] pub out: PathBuf,
    /// Export and bundle only this branch instead of the full database file.
    #[arg(short = 'b', long = "branch", value_name = "NAME")] pub branch: Option<String>,
    /// Human-readable description recorded in the bundle manifest.
    #[arg(long = "description", value_name = "TEXT")] pub description: Option<String>,
    /// Overwrite the output archive if it already exists.
    #[arg(long)] pub force: bool,
}

/// Arguments for `pgarbor bundle unpack`.
#[derive(Args, Debug)]
pub struct BundleUnpackArgs {
    /// Input `.pgabundle` archive to unpack.
    #[arg(value_name = "BUNDLE")]
    pub bundle: PathBuf,
    /// Output `.pga` database file path.
    #[arg(short = 'o', long = "out", value_name = "OUT")]
    pub out: PathBuf,
    /// Also run full container verification on the unpacked file before finalizing it.
    #[arg(long)]
    pub verify: bool,
    /// Overwrite the output file if it already exists.
    #[arg(long)]
    pub force: bool,
}

/// Arguments for `pgarbor bundle inspect`.
#[derive(Args, Debug)]
pub struct BundleInspectArgs {
    /// Input `.pgabundle` archive to inspect.
    #[arg(value_name = "BUNDLE")] pub bundle: PathBuf,
}
/// Arguments for `pgarbor bundle oci-manifest`.
#[derive(Args, Debug)]
pub struct BundleOciManifestArgs {
    /// Input `.pgabundle` archive referenced by the OCI manifest.
    #[arg(value_name = "BUNDLE")] pub bundle: PathBuf,
    /// Target OCI image reference (`REGISTRY/REPO:TAG`).
    #[arg(long = "ref", value_name = "REGISTRY/REPO:TAG")] pub reference: String,
}
/// Arguments for `pgarbor top`.
#[derive(Args, Debug)]
pub struct TopArgs {
    /// Database `.pga` file to monitor.
    #[arg(value_name = "FILE")] pub file: PathBuf,
    /// Refresh interval in milliseconds.
    #[arg(long = "interval-ms", default_value_t = 1000, value_name = "MS")] pub interval_ms: u64,
    /// Print one frame and exit with status 0.
    #[arg(long)] pub once: bool,
}
/// Arguments for `pgarbor lsp`.
#[derive(Args, Debug)]
pub struct LspArgs {
    /// Optional `.pga` database file for live catalog completions and bind diagnostics.
    #[arg(value_name = "FILE")] pub file: Option<PathBuf>,
    #[command(flatten)] pub db: DbFlag,
    /// Branch to inspect when a database file is attached (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")] pub branch: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("pgarbor").chain(args.iter().copied()))
    }

    #[test]
    fn command_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn harness_contract_argv_parses() {
        let c = parse(&["create", "x.pga"]).unwrap();
        assert!(matches!(c.command, Command::Init(_)));
        let c = parse(&["serve", "x.pga", "--host", "127.0.0.1", "--port", "0", "--branch", "main"]).unwrap();
        match c.command {
            Command::Serve(s) => { assert_eq!(s.opts.port, 0); assert_eq!(s.target.branch.as_deref(), Some("main")); }
            _ => panic!("not serve"),
        }
    }

    #[test]
    fn branch_exec_takes_trailing_command() {
        let c = parse(&["branch", "exec", "feature/auth", "--db", "d.pga", "--", "npm", "test"]).unwrap();
        match c.command {
            Command::Branch(BranchCommand::Exec(e)) => {
                assert_eq!(e.branch.as_deref(), Some("feature/auth"));
                assert_eq!(e.command.len(), 2);
            }
            _ => panic!("not branch exec"),
        }
    }
}

#[cfg(test)]
mod example_tests {
    use super::*;
    use clap::CommandFactory;

    /// Split one example line into words the way a POSIX shell would for the simple forms used in
    /// the help: whitespace separates, single quotes group.
    fn shell_words(line: &str) -> Vec<String> {
        let (mut words, mut cur, mut in_word, mut quoted) = (Vec::new(), String::new(), false, false);
        for ch in line.chars() {
            match ch {
                '\'' => { quoted = !quoted; in_word = true; }
                c if c.is_whitespace() && !quoted => { if in_word { words.push(std::mem::take(&mut cur)); in_word = false; } }
                c => { cur.push(c); in_word = true; }
            }
        }
        if in_word { words.push(cur); }
        words
    }

    /// Every command (path, help text) of the grammar, the top level first.
    fn every_command(cmd: &clap::Command, path: &str, out: &mut Vec<(String, Option<String>)>) {
        out.push((path.to_string(), cmd.get_after_help().map(|s| s.to_string())));
        for sub in cmd.get_subcommands().filter(|c| c.get_name() != "help") {
            every_command(sub, &format!("{path} {}", sub.get_name()), out);
        }
    }

    #[test]
    fn shell_words_group_quotes() {
        assert_eq!(shell_words("pgarbor exec a.pga -c 'select 1 from t'"), vec!["pgarbor", "exec", "a.pga", "-c", "select 1 from t"]);
        assert_eq!(shell_words("  pgarbor   status  "), vec!["pgarbor", "status"]);
    }

    #[test]
    fn every_command_has_examples_and_each_example_parses() {
        let mut cmd = Cli::command();
        cmd.build();
        let mut commands = Vec::new();
        every_command(&cmd, "pgarbor", &mut commands);
        assert!(commands.len() > 30, "the grammar lost commands: {}", commands.len());
        let mut checked = 0;
        for (path, help) in &commands {
            let help = help.as_deref().unwrap_or_else(|| panic!("`{path}` has no examples in its --help"));
            let examples: Vec<&str> = help.lines().map(str::trim).filter(|l| l.starts_with("pgarbor ")).collect();
            assert!(!examples.is_empty(), "`{path}` has an Examples section with no example line");
            for line in examples {
                let words = shell_words(line);
                if let Err(e) = Cli::try_parse_from(&words) {
                    panic!("example `{line}` of `{path}` does not parse: {e}");
                }
                checked += 1;
            }
        }
        assert!(checked >= 60, "only {checked} examples checked");
    }
}
