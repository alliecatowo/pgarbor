# CLI amendment — local dashboard

Extend the CLI grammar, command index and dispatcher with `pgarbor dashboard start [--dir DIR] [--port PORT]`.
Existing commands, exit codes and engine contracts are unchanged. Directory selection is explicit flag,
then PGARBOR_DIR, then the current directory. This command manages a directory independently of the
single-file target flags. Port zero (default) selects an available IPv4 loopback port.

The CLI embeds the console sources and package lock and launches Node.js 22.12+ with the current CLI
executable as its database adapter. The first launch for a given source bundle runs npm ci with install
scripts disabled and builds the UI in a private per-user directory. Subsequent launches reuse the build.
This adds no npm or Node requirement to building the CLI or running other commands.

The foreground process prints one private URL to stdout (also with -q), or one JSON line with dir and
url fields under --json. Its URL fragment grants write access. Keep it out of logs. Startup failures
use the standard error format. An occupied port exits 2. Terminating the foreground process stops
the console. Each database operation uses a separate CLI process and session.

Add `exec --command-stdin` (exclusive with `-c` and `-f`) to send a query string on stdin
with the same implicit transaction behavior as `-c`. The console uses it for all SQL,
including queries larger than a Windows command line. Plain stdin remains a script.
