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

#[path = "cli_cmds.rs"]
mod cli_cmds;
#[path = "cli_branch.rs"]
mod cli_branch;

pub use self::cli_branch::*;
pub use self::cli_cmds::*;
