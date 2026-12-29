//! Run the dashboard shipped with this binary, independent of the source checkout.
use crate::cli::DashboardCommand;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::signals;
use std::process::{Command, Stdio};
use std::time::Duration;

macro_rules! asset {
    ($name:literal) => {
        include_str!(concat!("../../assets/dashboard/", $name))
    };
}

pub fn run(ctx: &mut Ctx, args: &DashboardCommand) -> CliResult {
    let DashboardCommand::Start { dir, port } = args;
    let folder = dir.clone()
        .or_else(|| std::env::var_os("PGARBOR_DIR").map(Into::into))
        .unwrap_or_else(|| ".".into());
    let exe = std::env::current_exe().map_err(|e| CliError::io("locating pgarbor", &e))?;
    let files = serde_json::json!({
        "package.json": asset!("package.json"),
        "package-lock.json": asset!("package-lock.json"),
        "app.jsx": asset!("app.jsx"),
        "index.html": asset!("index.html"),
        "style.css": asset!("style.css"),
        "server.mjs": asset!("server.mjs")
    });
    let _guard = signals::guard().map_err(|e| CliError::io("installing signal handlers", &e))?;
    let mut child = Command::new("node")
        .args(["--input-type=module", "--eval", asset!("launch.mjs")])
        .env("PGARBOR_BIN", exe)
        .env("PGARBOR_DIR", folder)
        .env("PGARBOR_PORT", port.to_string())
        .env("PGARBOR_OUTPUT", if ctx.json { "json" } else if ctx.quiet { "quiet" } else { "human" })
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| CliError::io("starting dashboard (requires Node.js 22.12+ and npm)", &e))?;
    if let Some(input) = child.stdin.take() {
        if let Err(error) = serde_json::to_writer(input, &files) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CliError::failure(format!("sending dashboard assets: {error}")));
        }
    }
    let mut stopping = false;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| CliError::io("waiting for dashboard", &e))? {
            if stopping || signals::shutdown_requested() { return Ok(Exit::OK); }
            return Ok(Exit(status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)));
        }
        if signals::shutdown_requested() && !stopping {
            // The console drains the current CLI operation before it exits.
            stopping = true;
            signals::send_signal(child.id(), signals::SIGTERM);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    const ASSETS: [(&str, &str); 7] = [
        ("package.json", include_str!("../../assets/dashboard/package.json")),
        ("package-lock.json", include_str!("../../assets/dashboard/package-lock.json")),
        ("app.jsx", include_str!("../../assets/dashboard/app.jsx")),
        ("index.html", include_str!("../../assets/dashboard/index.html")),
        ("style.css", include_str!("../../assets/dashboard/style.css")),
        ("server.mjs", include_str!("../../assets/dashboard/server.mjs")),
        ("launch.mjs", include_str!("../../assets/dashboard/launch.mjs")),
    ];

    #[test]
    fn vendored_dashboard_assets_match_workspace_root() {
        let root_dashboard = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dashboard");
        if !root_dashboard.is_dir() {
            return;
        }
        for (name, embedded) in ASSETS {
            let source_path = root_dashboard.join(name);
            let source = std::fs::read(&source_path)
                .unwrap_or_else(|e| panic!("failed reading {}: {e}", source_path.display()));
            assert_eq!(
                embedded.as_bytes(),
                source.as_slice(),
                "vendored asset {name} drifted from {}",
                source_path.display()
            );
        }
    }

    #[test]
    fn studio_assets_enforce_security_defaults() {
        let server = include_str!("../../assets/dashboard/server.mjs");
        assert!(server.contains(".listen(port, '127.0.0.1', done)"), "must bind loopback only");
        assert!(server.contains("Bearer "), "must enforce Bearer token auth");
        assert!(server.contains("req.headers.origin !== origin"), "must check Origin header");
        assert!(server.contains("req.headers.host !== host"), "must check Host header");
        assert!(server.contains("Content-Security-Policy"), "must set CSP header");
        assert!(server.contains("payload.allowWrite === true"), "row edits must require explicit read-write opt-in");
        assert!(server.contains("payload.confirm === true"), "compaction must require explicit confirmation");
        assert!(server.contains("'agent-trace'"), "must integrate agent-trace branch diff");

        let app = include_str!("../../assets/dashboard/app.jsx");
        assert!(!app.contains("dangerouslySetInnerHTML"), "must never use dangerouslySetInnerHTML");
        assert!(app.contains("Branch DAG"), "must include Branch DAG view");
        assert!(app.contains("Read-only rewind preview"), "must include read-only rewind preview");
        assert!(app.contains("Interactive Flamegraph"), "must include EXPLAIN flamegraph");
        assert!(app.contains("Nearest neighbors"), "must include pgvector neighbor explorer");
        assert!(app.contains("pg_stat_statements"), "must include slow-query inspector");
    }
}
