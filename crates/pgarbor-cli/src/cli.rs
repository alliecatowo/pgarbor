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
//! exec  [FILE] [target flags] (-c SQL | -f FILE | stdin) [--continue-on-error] [--single-transaction]
//! status|inspect|verify|compact|doctor [FILE]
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
#[command(name = "pgarbor", version, about = "PGArbor: a single-file, branch-native, PostgreSQL-compatible database", propagate_version = true)]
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
    /// Client authentication method.
    #[arg(long, value_enum, default_value_t = AuthArg::Auto)]
    pub auth: AuthArg,
    /// Maximum number of simultaneous sessions.
    #[arg(long, default_value_t = 100)]
    pub max_connections: usize,
    /// Allow non-loopback `--host` (requires --auth password|md5|scram-sha-256; there is no TLS yet).
    #[arg(long)]
    pub allow_nonloopback: bool,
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
    #[value(name = "scram-sha-256")]
    ScramSha256,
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
    #[command(visible_alias = "create")]
    Init(InitArgs),
    /// Serve a branch over the PostgreSQL wire protocol.
    Serve(ServeArgs),
    /// Open an interactive SQL shell (like psql) on a database file.
    Shell(ShellArgs),
    /// Run SQL from -c, -f or stdin and print results.
    Exec(ExecArgs),
    /// Show a one-screen summary of a database file.
    Status(FileArgs),
    /// Report the structure and space use of a database file in detail.
    Inspect(InspectArgs),
    /// Check a database file for damage (checksums and structure).
    Verify(VerifyArgs),
    /// Shrink a database file by rewriting it without unused pages.
    Compact(CompactArgs),
    /// Find and explain problems with a database file or its environment.
    Doctor(FileArgs),
    /// Print version and build information.
    Version,
    /// Write a plain-SQL dump of one branch.
    Dump(DumpArgs),
    /// Run a SQL dump or script into a branch.
    Import(ImportArgs),
    /// Create, list, compare, reset, copy and delete branches.
    #[command(subcommand)]
    Branch(BranchCommand),
    /// Print a shell completion script for pgarbor on stdout.
    Completions(CompletionsArgs),
    /// Print the top-level man page, or write one page per command into a directory.
    Man(ManArgs),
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
    #[arg(long, default_value = "postgres")]
    pub user: String,
    /// Database name the session reports.
    #[arg(long, default_value = "postgres")]
    pub database: String,
    /// Run this SQL and exit (like psql -c).
    #[arg(short = 'c', long, value_name = "SQL")]
    pub command: Option<String>,
    /// Run this script file and exit (like psql -f).
    #[arg(short = 'f', long, value_name = "FILE")]
    pub script: Option<PathBuf>,
    /// Open the database read-only.
    #[arg(long)]
    pub read_only: bool,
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
    #[arg(long, conflicts_with = "data_only")]
    pub schema_only: bool,
    /// Dump only data, no object definitions.
    #[arg(long)]
    pub data_only: bool,
    /// Emit data as `COPY ... FROM stdin` blocks instead of INSERT statements.
    #[arg(long)]
    pub copy: bool,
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

// `pgarbor branch ...`
// CONTRACT
#[derive(Subcommand, Debug)]
pub enum BranchCommand {
    /// Create a branch from the default branch, another branch, or a snapshot.
    Create(BranchCreateArgs),
    /// List branches (`--all` includes deleted ones that are still retained).
    List(BranchListArgs),
    /// Write a `.pgabranch` handle file.
    Link(BranchLinkArgs),
    /// Check that a `.pgabranch` handle still finds its database and branch.
    Resolve(BranchResolveArgs),
    /// Run a command with DATABASE_URL pointing at a branch listener.
    Exec(BranchExecArgs),
    /// Serve a named branch (same as `serve --branch NAME`).
    Serve(BranchServeArgs),
    /// Rename a branch.
    Rename(BranchRenameArgs),
    /// Delete a branch; its data is retained for `restore` unless `--purge`.
    Delete(BranchDeleteArgs),
    /// Reset a branch to a snapshot, another branch, its parent, or its own fork point.
    Reset(BranchResetArgs),
    /// Compare two branches and report what differs.
    Compare(BranchCompareArgs),
    /// Show the schema changes of a branch since its fork point (table rows are not compared).
    Diff(BranchDiffArgs),
    /// Apply a branch's row and sequence changes to its parent; refuses if the two conflict.
    Apply(BranchApplyArgs),
    /// Give up a branch's fork point so that compaction can reclaim the pages it holds.
    ReleaseFork(BranchReleaseForkArgs),
    /// Copy a branch into its own database file, by an instant reflink clone when possible.
    Detach(BranchDetachArgs),
    /// Copy a branch into its own compacted database file, always by a full copy.
    Export(BranchExportArgs),
    /// Create, list and drop named snapshots of a branch.
    #[command(subcommand)]
    Snapshot(SnapshotCommand),
    /// Bring back a deleted branch that is still retained.
    Restore(BranchRestoreArgs),
    /// Permanently remove all deleted branches that are still retained.
    Purge(BranchPurgeArgs),
    /// Change the default branch.
    SetDefault(BranchSetDefaultArgs),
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
    Create { #[doc = "Branch to take the snapshot of."] branch: String, #[doc = "Snapshot name."] label: String, #[command(flatten)] db: DbFlag },
    /// List the named snapshots of a branch.
    List { #[doc = "Branch whose snapshots to list."] branch: String, #[command(flatten)] db: DbFlag },
    /// Remove a named snapshot of a branch.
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
            Command::Serve(s) => {
                assert_eq!(s.opts.port, 0);
                assert_eq!(s.target.branch.as_deref(), Some("main"));
            }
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
