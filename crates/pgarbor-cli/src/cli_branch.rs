use std::path::PathBuf;

use clap::{ArgAction, Args, Subcommand};

use super::{DbFlag, ServeOpts, StrategyArg};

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
    use super::super::*;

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
    use super::super::*;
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
