//! `pgarbor standby --primary <url> --data <file>`: follow a PGArbor primary's streaming
//! replication endpoint, apply streamed pages atomically, serve read-only SQL queries, and run
//! independent reclaim.
use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use pgarbor_repl::{StandbyConfig, StandbyNode};

use crate::cli::AuthArg;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

#[derive(Args, Debug, Clone)]
pub struct StandbyArgs {
    /// Primary replication URL (e.g. `pgarbor-repl://127.0.0.1:5439`).
    #[arg(long, value_name = "URL")]
    pub primary: String,
    /// Local standby `.pga` database file.
    #[arg(long, value_name = "FILE")]
    pub data: PathBuf,
    /// Interface to bind for read-only client queries.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// TCP port for read-only client queries (0 picks a free port).
    #[arg(long, default_value_t = 5433)]
    pub port: u16,
    /// Client authentication method.
    #[arg(long, value_enum, default_value_t = AuthArg::Auto)]
    pub auth: AuthArg,
    /// Maximum simultaneous read-only sessions.
    #[arg(long, default_value_t = 100)]
    pub max_connections: usize,
    /// Allow non-loopback `--host` (requires password auth).
    #[arg(long)]
    pub allow_nonloopback: bool,
    /// Interval between independent standby reclaim passes (ms).
    #[arg(long, default_value_t = 60_000)]
    pub reclaim_interval_ms: u64,
    /// Grace time before unmarked pages are punched (seconds).
    #[arg(long, default_value_t = 600)]
    pub reclaim_grace_secs: u64,
    /// Report reclaim candidates without punching holes.
    #[arg(long)]
    pub reclaim_report_only: bool,
    /// Delay between reconnect attempts on transient network loss (ms).
    #[arg(long, default_value_t = 250)]
    pub reconnect_interval_ms: u64,
    /// Explicitly allow full resync if the primary reports lineage divergence.
    #[arg(long)]
    pub allow_full_copy: bool,
}

pub fn run(ctx: &mut Ctx, args: &StandbyArgs) -> CliResult<Exit> {
    crate::signals::install()?;
    let mut cfg = StandbyConfig::new(&args.primary, &args.data);
    cfg.read_host = args.host.clone();
    cfg.read_port = args.port;
    cfg.auth = match args.auth {
        AuthArg::Auto => pgarbor_wire::AuthPolicy::Auto,
        AuthArg::Cert => pgarbor_wire::AuthPolicy::Cert,
        AuthArg::Trust => pgarbor_wire::AuthPolicy::Trust,
        AuthArg::Password => pgarbor_wire::AuthPolicy::Password,
        AuthArg::Md5 => pgarbor_wire::AuthPolicy::Md5,
        AuthArg::ScramSha256 => pgarbor_wire::AuthPolicy::ScramSha256,
        AuthArg::Oidc => pgarbor_wire::AuthPolicy::Oidc,
    };
    cfg.max_connections = args.max_connections;
    cfg.allow_nonloopback = args.allow_nonloopback;
    cfg.reclaim_interval = Duration::from_millis(args.reclaim_interval_ms);
    cfg.reclaim_grace = Duration::from_secs(args.reclaim_grace_secs);
    cfg.reclaim_report_only = args.reclaim_report_only;
    cfg.reconnect_interval = Duration::from_millis(args.reconnect_interval_ms);
    cfg.allow_full_copy = args.allow_full_copy;

    let node = StandbyNode::start(cfg).map_err(CliError::from)?;
    if let Err(err) = node.wait_ready(Duration::from_secs(60)) {
        node.shutdown();
        return Err(CliError::from(err));
    }
    let addr = node.read_addr().ok_or_else(|| {
        node.shutdown();
        CliError::internal("standby read server has no TCP listener")
    })?;
    let url = node.read_url("postgres", "postgres").unwrap_or_default();
    if ctx.json {
        ctx.emit_json_line(&serde_json::json!({
            "event": "standby_listening",
            "host": args.host,
            "port": addr.port(),
            "url": url,
            "primary": args.primary,
            "data": args.data.display().to_string(),
        }))?;
    } else {
        ctx.out_line(&format!("pgarbor: standby listening on {}:{}", args.host, addr.port()));
        ctx.info(&format!("pgarbor: url: {url}"));
    }

    let mut fatal = None;
    while !crate::signals::shutdown_requested() {
        if let Some(err) = node.fatal_error() {
            fatal = Some(err);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    node.shutdown();
    if let Some(err) = fatal {
        return Err(CliError::from(err));
    }
    Ok(Exit::OK)
}
