//! Command routing. Fully implemented, no lease.
use crate::cli::{Cli, Command};
use crate::cmd;
use crate::ctx::{CliResult, Ctx};
use crate::exit::Exit;
use crate::paths;

/// Run the parsed command line.
pub fn dispatch(ctx: &mut Ctx, cli: &Cli) -> CliResult<Exit> {
    match &cli.command {
        Command::Init(a) => cmd::init::run(ctx, a),
        Command::Serve(a) => cmd::serve::run(ctx, a),
        Command::Shell(a) => cmd::shell::run(ctx, a),
        Command::Exec(a) => cmd::exec::run(ctx, a),
        Command::Status(a) => cmd::status::run(ctx, a),
        Command::Inspect(a) => cmd::inspect::run(ctx, a),
        Command::Verify(a) => cmd::verify::run(ctx, a),
        Command::Compact(a) => cmd::compact::run(ctx, a),
        Command::Doctor(a) => cmd::doctor::run(ctx, a),
        Command::GitHook(a) => cmd::git_hook::run(ctx, a),
        Command::Guard(a) => cmd::guard::run(ctx, a),
        Command::Advisor(a) => cmd::advisor::run(ctx, a),
        Command::Dashboard(a) => cmd::dashboard::run(ctx, a),
        Command::Version => cmd::version::run(ctx),
        Command::Mcp(a) => cmd::mcp::run(ctx, a),
        Command::Dump(a) => cmd::dump::run(ctx, a),
        Command::Import(a) => cmd::import::run(ctx, a),
        Command::Backup(a) => cmd::backup::run(ctx, a),
        Command::Restore(a) => cmd::restore::run(ctx, a),
        Command::Archive(a) => cmd::archive::run(ctx, a),
        Command::Standby(a) => cmd::standby::run(ctx, a),
        Command::Promote(a) => cmd::promote::run(ctx, a),
        Command::Replicate(a) => cmd::replicate::run(ctx, a),
        Command::Run(a) => cmd::run::run(ctx, &cmd::run::RunSpec {
            branch: a.branch.clone(),
            ephemeral: a.ephemeral,
            from: a.from.clone(),
            expires: a.expires.clone(),
            user: a.user.clone(),
            database: a.database.clone(),
            env_name: a.env_name.clone(),
            force_env: a.force_env,
            db: crate::cli::DbFlag { db: a.db.db.clone() },
            command: a.command.clone(),
        }),
        Command::History(a) => cmd::history::run(ctx, &a.branch, &a.db),
        Command::Rewind(a) => cmd::branch::dx::rewind(ctx, a),
        Command::Bisect(a) => cmd::bisect::run(ctx, a),
        Command::Branch(b) => cmd::branch::run(ctx, b),
        Command::Open(a) => cmd::open::run(ctx, a),
        Command::Completions(a) => cmd::completions::run(ctx, a),
        Command::Man(a) => cmd::man::run(ctx, a),
        Command::Complete(a) => cmd::complete::run(ctx, a),
        Command::Migrate(a) => cmd::migrate::run_migrate(ctx, a),
        Command::DiffSql(a) => cmd::migrate::run_diff_sql(ctx, a),
        Command::PlanDiff(a) => cmd::migrate::run_plan_diff(ctx, a),
        Command::Pull(a) => cmd::pull::run(ctx, a),
        Command::Push(a) => cmd::oci::run_push(ctx, a),
        Command::Bundle(a) => cmd::bundle::run(ctx, a),
        Command::Schema(a) => cmd::schema::run(ctx, a),
        Command::Key(a) => cmd::key::run(ctx, a),
        Command::Lsp(a) => cmd::lsp::run(ctx, a),
        Command::Top(a) => cmd::top::run(ctx, a),
        Command::PgTar(a) => cmd::backup_bridge::run(ctx, a),
        Command::Capsule(a) => cmd::capsule::run(ctx, a),
        Command::Shadow(a) => cmd::shadow::run(ctx, a),
    }
}

/// Shared by commands taking `[FILE] --db`.
pub fn db_path_of(file: &Option<std::path::PathBuf>, db: &crate::cli::DbFlag) -> CliResult<std::path::PathBuf> {
    paths::resolve_db(file.as_deref(), db.db.as_deref())
}
