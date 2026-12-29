#!/usr/bin/env python3
"""Real-world CLI, backup, benchmark & GUI-introspection drop-in matrix for PGArbor (#189).

Pure Python stdlib runner that discovers ONLY already-installed local tools (host binaries
or tools inside an already-running PostgreSQL Docker container such as `pgarbor-oracle-187`)
with ZERO downloads or installs.

Exercises a live PGArbor server across:
  1. `psql` meta-commands (`\\l`, `\\dn`, `\\du`, `\\dt`, `\\d+`, `\\di`, `\\dv`, `\\dm`,
     `\\ds`, `\\df`, `\\dT`, `\\dx`, `\\dp`, `\\timing`, `\\copy`, `\\x`).
  2. DBeaver / pgAdmin-style catalog introspection SQL queries executed via `psql`
     (`pg_database`, `pg_namespace`, `pg_class`, `pg_attribute`, `pg_constraint`,
     `pg_index`, `pg_proc`, `pg_roles`/`pg_auth_members`, `pg_type`/`pg_enum`,
     `pg_trigger`, `pg_extension`/`pg_available_extensions`, `pg_stat_activity`/`pg_locks`).
  3. `pg_dumpall` (roles, group membership, grants, multiple databases, full dump & restore
     into a fresh PGArbor instance) plus `pg_dump` / `pg_restore` (`-Fc`, `-Ft`, `--schema-only`).
  4. `pgbench` smoke workloads under explicitly disclosed durability settings:
     - Fast mode: `fsync=off, synchronous_commit=off`
     - Durable mode: `fsync=on, synchronous_commit=on`
  5. Honest local availability audit for optional external tools & ORM stacks
     (`pgbouncer`, `postgrest`, `alembic`, `prisma`, `drizzle-kit`, `node-pg`, `sqlx`,
     `java`/JDBC/Flyway, `dotnet`/Npgsql, `ruby`/Rails, `php`/PDO, plus cached Python/Go
     ecosystems if available offline).

Examples:
  python3 tests/apps/dropin_tools_matrix.py --self-test
  python3 tests/apps/dropin_tools_matrix.py --pgarbor-bin /path/to/pgarbor
  python3 tests/apps/dropin_tools_matrix.py --pgarbor-bin /path/to/pgarbor --json
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass, field
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable
import unittest
from urllib.parse import urlparse


REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_DOCKER_CONTAINERS = ("pgarbor-oracle-187", "pgarbor-harness-pg187")


@dataclass
class CheckResult:
    category: str
    name: str
    status: str  # PASS | FAIL | SKIP
    detail: str
    duration_ms: float = 0.0
    metadata: dict[str, Any] = field(default_factory=dict)


@dataclass
class ToolInfo:
    name: str
    available: bool
    source: str  # "host" | "docker:<container>" | "missing"
    path: str | None = None
    version: str | None = None
    container: str | None = None


@dataclass
class PgTarget:
    host: str
    port: int
    user: str
    database: str
    password: str | None = None


def redact_secrets(text: str, extra_secrets: tuple[str, ...] = ()) -> str:
    """Scrub ephemeral passwords or DSN credentials from diagnostic strings."""
    out = text
    for secret in extra_secrets:
        if secret:
            out = out.replace(secret, "<redacted>")
    out = re.sub(r"(postgres(?:ql)?://[^:/@\s]+:)[^@\s]+(@)", r"\1<redacted>\2", out)
    out = re.sub(r"(PGPASSWORD=)[^\s'\"]+", r"\1<redacted>", out)
    return out


def normalize_version(raw: str) -> str:
    line = raw.strip().splitlines()[0] if raw.strip() else ""
    return line.strip()


def parse_pgbench_output(text: str) -> dict[str, Any]:
    """Extract key metrics from `pgbench` stdout/stderr."""
    metrics: dict[str, Any] = {}
    m_tx = re.search(r"number of transactions actually processed:\s*(\d+)(?:/(\d+))?", text)
    if m_tx:
        metrics["transactions_processed"] = int(m_tx.group(1))
        if m_tx.group(2):
            metrics["transactions_target"] = int(m_tx.group(2))
    m_fail = re.search(r"number of failed transactions:\s*(\d+)", text)
    if m_fail:
        metrics["failed_transactions"] = int(m_fail.group(1))
    m_lat = re.search(r"latency average\s*=\s*([0-9.]+)\s*ms", text)
    if m_lat:
        metrics["latency_avg_ms"] = float(m_lat.group(1))
    m_tps = re.search(r"tps\s*=\s*([0-9.]+)\s*\(([^)]+)\)", text)
    if m_tps:
        metrics["tps"] = float(m_tps.group(1))
        metrics["tps_note"] = m_tps.group(2).strip()
    m_scale = re.search(r"scaling factor:\s*(\d+)", text)
    if m_scale:
        metrics["scaling_factor"] = int(m_scale.group(1))
    m_clients = re.search(r"number of clients:\s*(\d+)", text)
    if m_clients:
        metrics["clients"] = int(m_clients.group(1))
    m_threads = re.search(r"number of threads:\s*(\d+)", text)
    if m_threads:
        metrics["threads"] = int(m_threads.group(1))
    m_dur = re.search(r"duration:\s*([0-9.]+)\s*s", text)
    if m_dur:
        metrics["duration_s"] = float(m_dur.group(1))
    return metrics


def parse_dsn(dsn: str) -> PgTarget:
    parsed = urlparse(dsn)
    if parsed.scheme not in ("postgres", "postgresql"):
        raise ValueError(f"unsupported DSN scheme: {parsed.scheme!r}")
    return PgTarget(
        host=parsed.hostname or "127.0.0.1",
        port=parsed.port or 5432,
        user=parsed.username or "postgres",
        database=(parsed.path or "/postgres").lstrip("/") or "postgres",
        password=parsed.password,
    )


def summarize_results(results: list[CheckResult]) -> dict[str, int]:
    passed = sum(1 for r in results if r.status == "PASS")
    failed = sum(1 for r in results if r.status == "FAIL")
    skipped = sum(1 for r in results if r.status == "SKIP")
    return {
        "passed": passed,
        "failed": failed,
        "skipped": skipped,
        "total": len(results),
    }


def build_tool_cmd(
    tool: ToolInfo,
    args: list[str],
    target: PgTarget,
    *,
    database: str | None = None,
    use_docker_host: bool = True,
    interactive: bool = False,
) -> tuple[list[str], dict[str, str]]:
    """Build subprocess argv + env without exposing passwords on argv."""
    env = os.environ.copy()
    if target.password is not None:
        env["PGPASSWORD"] = target.password
    env["PGCONNECT_TIMEOUT"] = "10"

    host = target.host
    if tool.source.startswith("docker:") and use_docker_host and host in ("127.0.0.1", "localhost", "0.0.0.0"):
        host = "host.docker.internal"

    db = database if database is not None else target.database
    conn_args = ["-h", host, "-p", str(target.port), "-U", target.user]
    if tool.name != "pg_dumpall":
        conn_args.extend(["-d", db])

    if tool.source == "host":
        return [tool.path or tool.name, *conn_args, *args], env

    if tool.source.startswith("docker:") and tool.container:
        docker_cmd = ["docker", "exec"]
        if interactive:
            docker_cmd.append("-i")
        if target.password is not None:
            # Passes variable value via child env, never on argv.
            docker_cmd.extend(["-e", "PGPASSWORD"])
        docker_cmd.extend(["-e", "PGCONNECT_TIMEOUT", tool.container, tool.name, *conn_args, *args])
        return docker_cmd, env

    raise RuntimeError(f"tool {tool.name} is not available")


def _probe_host_or_docker(name: str, docker_container: str | None) -> ToolInfo:
    host_path = shutil.which(name)
    if host_path:
        try:
            res = subprocess.run([host_path, "--version"], capture_output=True, text=True, timeout=5)
            ver = normalize_version(res.stdout or res.stderr)
        except (OSError, subprocess.SubprocessError):
            ver = None
        return ToolInfo(name=name, available=True, source="host", path=host_path, version=ver)

    if docker_container:
        try:
            which = subprocess.run(
                ["docker", "exec", docker_container, "which", name],
                capture_output=True,
                text=True,
                timeout=5,
            )
            if which.returncode == 0 and which.stdout.strip():
                path = which.stdout.strip().splitlines()[0]
                ver_res = subprocess.run(
                    ["docker", "exec", docker_container, name, "--version"],
                    capture_output=True,
                    text=True,
                    timeout=5,
                )
                ver = normalize_version(ver_res.stdout or ver_res.stderr)
                return ToolInfo(
                    name=name,
                    available=True,
                    source=f"docker:{docker_container}",
                    path=path,
                    version=ver,
                    container=docker_container,
                )
        except (OSError, subprocess.SubprocessError):
            pass

    return ToolInfo(name=name, available=False, source="missing")


def detect_docker_pg_container(explicit: str | None) -> str | None:
    if explicit is not None:
        return explicit or None
    if not shutil.which("docker"):
        return None
    try:
        res = subprocess.run(
            ["docker", "ps", "--format", "{{.Names}}"],
            capture_output=True,
            text=True,
            timeout=5,
        )
        if res.returncode != 0:
            return None
        running = {line.strip() for line in res.stdout.splitlines() if line.strip()}
    except (OSError, subprocess.SubprocessError):
        return None
    for name in DEFAULT_DOCKER_CONTAINERS:
        if name in running:
            return name
    return None


def probe_external_tools() -> list[dict[str, Any]]:
    """Honest local-only availability probe for #189 tools & ORM stacks (zero downloads)."""
    items: list[dict[str, Any]] = []

    def check_bin(name: str, ver_args: list[str] | None = None, note: str = "") -> dict[str, Any]:
        p = shutil.which(name)
        if not p:
            return {"tool": name, "installed": False, "version": None, "status": "SKIP", "note": note or "not installed locally"}
        ver = None
        try:
            r = subprocess.run([p, *(ver_args or ["--version"])], capture_output=True, text=True, timeout=5)
            ver = normalize_version(r.stdout or r.stderr)
            if name == "java" and "Unable to locate a Java Runtime" in (r.stdout + r.stderr):
                return {"tool": name, "installed": False, "version": None, "status": "SKIP", "note": "macOS stub only; no JDK installed"}
        except (OSError, subprocess.SubprocessError):
            ver = None
        return {"tool": name, "installed": True, "version": ver, "status": "PRESENT", "note": note}

    for tool, vargs, note in [
        ("pgbouncer", ["--version"], "needed for live transaction-mode pooler E2E"),
        ("postgrest", ["--version"], "needed for live upstream PostgREST HTTP E2E"),
        ("alembic", ["--version"], "Python migration tool (not installed / not in offline uv cache)"),
        ("prisma", ["--version"], "needs tests/apps/prisma node_modules"),
        ("drizzle-kit", ["--version"], "needs tests/apps/drizzle node_modules"),
        ("java", ["-version"], "needed for JDBC / Flyway"),
        ("mvn", ["-v"], "needed for JDBC / Flyway"),
        ("gradle", ["-v"], "needed for JDBC / Flyway"),
        ("dotnet", ["--version"], "SDK check; Npgsql NuGet package not cached"),
        ("ruby", ["--version"], "needed for Rails ActiveRecord"),
        ("bundle", ["--version"], "needed for Rails ActiveRecord"),
        ("php", ["--version"], "needed for PDO_PGSQL"),
        ("go", ["version"], "Go toolchain (pgx v5.13.0 cached offline)"),
        ("node", ["--version"], "Node.js runtime"),
        ("pnpm", ["--version"], "pnpm (tests/apps/{node-pg,drizzle,prisma} lack node_modules)"),
    ]:
        items.append(check_bin(tool, vargs, note))

    # Check fixture node_modules explicitly (zero installs).
    for app in ("node-pg", "drizzle", "prisma"):
        nm = REPO_ROOT / "tests" / "apps" / app / "node_modules"
        items.append({
            "tool": f"fixture:{app}",
            "installed": nm.is_dir(),
            "version": None,
            "status": "PRESENT" if nm.is_dir() else "SKIP",
            "note": "node_modules present" if nm.is_dir() else "node_modules missing (zero-download mode)",
        })

    # Check sqlx offline availability without modifying workspace.
    sqlx_dir = REPO_ROOT / "tests" / "apps" / "sqlx"
    if sqlx_dir.is_dir() and shutil.which("cargo"):
        try:
            r = subprocess.run(
                ["cargo", "metadata", "--offline", "--locked", "--format-version=1"],
                cwd=sqlx_dir,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
            )
            ok = r.returncode == 0
        except (OSError, subprocess.SubprocessError):
            ok = False
        items.append({
            "tool": "fixture:sqlx",
            "installed": ok,
            "version": "0.8.6" if ok else None,
            "status": "PRESENT" if ok else "SKIP",
            "note": "offline cargo metadata OK" if ok else "missing crates in offline cargo cache",
        })

    # Check offline uv cache for Python ORM/driver suites.
    if shutil.which("uv"):
        for pkg in ("psycopg[binary]", "sqlalchemy", "pgvector", "django", "asyncpg", "psycopg2-binary", "alembic"):
            try:
                r = subprocess.run(
                    ["uv", "run", "--offline", "--no-project", "--with", pkg, "python3", "-c", "print('ok')"],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=15,
                )
                ok = r.returncode == 0
            except (OSError, subprocess.SubprocessError):
                ok = False
            items.append({
                "tool": f"uv-offline:{pkg}",
                "installed": ok,
                "version": None,
                "status": "PRESENT" if ok else "SKIP",
                "note": "cached offline" if ok else "not in offline uv cache",
            })

    return items


class PgArborServer:
    """Manage a temporary PGArbor `serve` process with SCRAM-SHA-256 auth when non-loopback."""

    def __init__(
        self,
        bin_path: str,
        *,
        bind_host: str = "127.0.0.1",
        fsync: str = "off",
        synchronous_commit: str = "off",
        extra_settings: list[str] | None = None,
        label: str = "main",
        password: str | None = None,
    ) -> None:
        self.bin_path = bin_path
        self.bind_host = bind_host
        self.fsync = fsync
        self.synchronous_commit = synchronous_commit
        self.extra_settings = extra_settings or []
        self.label = label
        self._tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self.db_path: Path | None = None
        self.proc: subprocess.Popen[str] | None = None
        self.port: int | None = None
        self.password: str | None = password
        self.log_path: Path | None = None
        self._log_file: Any = None

    def __enter__(self) -> PgTarget:
        self._tmpdir = tempfile.TemporaryDirectory(prefix=f"pgarbor_dropin_{self.label}_")
        self.db_path = Path(self._tmpdir.name) / f"{self.label}.pga"
        self.log_path = Path(self._tmpdir.name) / "serve.log"
        subprocess.run(
            [self.bin_path, "init", "--quiet", str(self.db_path)],
            check=True,
            capture_output=True,
            text=True,
        )

        auth_args: list[str] = ["--auth", "trust"]
        if self.bind_host not in ("127.0.0.1", "localhost", "::1"):
            if self.password is None:
                self.password = secrets.token_hex(16)
            subprocess.run(
                [self.bin_path, "exec", str(self.db_path), "-c", f"ALTER ROLE postgres WITH PASSWORD '{self.password}';"],
                check=True,
                capture_output=True,
                text=True,
            )
            auth_args = ["--auth", "scram-sha-256", "--allow-nonloopback"]

        cmd = [
            self.bin_path,
            "serve",
            str(self.db_path),
            "--host",
            self.bind_host,
            "--port",
            "0",
            "--no-registry",
            *auth_args,
            "-c",
            f"fsync={self.fsync}",
            "-c",
            f"synchronous_commit={self.synchronous_commit}",
        ]
        for setting in self.extra_settings:
            cmd.extend(["-c", setting])

        self._log_file = open(self.log_path, "w", encoding="utf-8")
        self.proc = subprocess.Popen(cmd, stdout=self._log_file, stderr=subprocess.STDOUT, text=True)

        deadline = time.time() + 15.0
        pattern = re.compile(r"listening on [^:]+:(\d+)")
        while time.time() < deadline:
            if self.proc.poll() is not None:
                text = self.log_path.read_text(encoding="utf-8", errors="replace")
                raise RuntimeError(f"pgarbor serve exited early ({self.proc.returncode}): {redact_secrets(text)}")
            text = self.log_path.read_text(encoding="utf-8", errors="replace")
            m = pattern.search(text)
            if m:
                self.port = int(m.group(1))
                break
            time.sleep(0.05)

        if self.port is None:
            raise RuntimeError("timed out waiting for pgarbor serve port")

        connect_host = "127.0.0.1" if self.bind_host == "0.0.0.0" else self.bind_host
        return PgTarget(
            host=connect_host,
            port=self.port,
            user="postgres",
            database="postgres",
            password=self.password,
        )

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self.proc is not None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
            self.proc = None
        if self._log_file is not None:
            self._log_file.close()
            self._log_file = None
        if self._tmpdir is not None:
            self._tmpdir.cleanup()
            self._tmpdir = None


class Runner:
    def __init__(self, *, quiet: bool = False, secrets_to_redact: list[str] | None = None) -> None:
        self.results: list[CheckResult] = []
        self.quiet = quiet
        self.secrets_to_redact = secrets_to_redact or []

    def add_secret(self, value: str | None) -> None:
        if value and value not in self.secrets_to_redact:
            self.secrets_to_redact.append(value)

    def _emit(self, res: CheckResult) -> None:
        if not self.quiet:
            print(f"{res.status:4s} [{res.category}] {res.name} ({res.duration_ms:.1f}ms) - {res.detail}", flush=True)

    def skip(self, category: str, name: str, reason: str) -> None:
        res = CheckResult(category=category, name=name, status="SKIP", detail=reason)
        self.results.append(res)
        self._emit(res)

    def run(self, category: str, name: str, fn: Callable[[], str | tuple[str, dict[str, Any]]]) -> bool:
        t0 = time.monotonic()
        try:
            out = fn()
            dt = (time.monotonic() - t0) * 1000.0
            if isinstance(out, tuple):
                detail, meta = out
            else:
                detail, meta = out, {}
            res = CheckResult(
                category=category,
                name=name,
                status="PASS",
                detail=redact_secrets(detail, tuple(self.secrets_to_redact)),
                duration_ms=round(dt, 2),
                metadata=meta,
            )
            self.results.append(res)
            self._emit(res)
            return True
        except Exception as exc:
            dt = (time.monotonic() - t0) * 1000.0
            msg = redact_secrets(str(exc), tuple(self.secrets_to_redact))
            if len(msg) > 500:
                msg = msg[:500] + "..."
            res = CheckResult(
                category=category,
                name=name,
                status="FAIL",
                detail=msg,
                duration_ms=round(dt, 2),
            )
            self.results.append(res)
            self._emit(res)
            return False


def exec_tool(
    tool: ToolInfo,
    target: PgTarget,
    args: list[str],
    *,
    database: str | None = None,
    stdin_bytes: bytes | None = None,
    timeout: int = 60,
    check: bool = True,
    secrets_to_redact: tuple[str, ...] = (),
) -> subprocess.CompletedProcess[bytes]:
    cmd, env = build_tool_cmd(
        tool,
        args,
        target,
        database=database,
        interactive=stdin_bytes is not None,
    )
    res = subprocess.run(cmd, input=stdin_bytes, capture_output=True, env=env, timeout=timeout)
    if check and res.returncode != 0:
        err = redact_secrets(res.stderr.decode("utf-8", errors="replace").strip(), secrets_to_redact)
        out = redact_secrets(res.stdout.decode("utf-8", errors="replace").strip(), secrets_to_redact)
        snippet = err or out or f"exit {res.returncode}"
        raise RuntimeError(f"{tool.name} failed (rc={res.returncode}): {snippet}")
    return res


def run_psql_sql(
    psql: ToolInfo,
    target: PgTarget,
    sql: str,
    *,
    database: str | None = None,
    on_error_stop: bool = True,
    tuples_only: bool = False,
    unaligned: bool = False,
    timeout: int = 60,
    check: bool = True,
    secrets_to_redact: tuple[str, ...] = (),
) -> subprocess.CompletedProcess[bytes]:
    args = ["-X", "-v", f"ON_ERROR_STOP={'1' if on_error_stop else '0'}"]
    if tuples_only:
        args.append("-t")
    if unaligned:
        args.append("-A")
    args.extend(["-f", "-"])
    return exec_tool(
        psql,
        target,
        args,
        database=database,
        stdin_bytes=sql.encode("utf-8"),
        timeout=timeout,
        check=check,
        secrets_to_redact=secrets_to_redact,
    )


SEED_SCHEMA_SQL = """
CREATE SCHEMA app;
COMMENT ON SCHEMA app IS 'Drop-in matrix application schema';

CREATE TYPE app.order_status AS ENUM ('pending', 'paid', 'refunded');

CREATE TABLE app.customers (
    id bigserial PRIMARY KEY,
    email text NOT NULL UNIQUE,
    meta jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE app.customers IS 'Customer records';
COMMENT ON COLUMN app.customers.email IS 'Unique contact email';

CREATE TABLE app.orders (
    id bigserial PRIMARY KEY,
    customer_id bigint NOT NULL REFERENCES app.customers(id) ON DELETE CASCADE,
    status app.order_status NOT NULL DEFAULT 'pending',
    amount numeric(12,2) NOT NULL CHECK (amount >= 0),
    note text,
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX idx_orders_customer ON app.orders(customer_id);
CREATE INDEX idx_orders_paid ON app.orders(amount) WHERE status = 'paid';

CREATE FUNCTION app.touch_updated_at() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.updated_at := now();
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_orders_touch
    BEFORE UPDATE ON app.orders
    FOR EACH ROW EXECUTE FUNCTION app.touch_updated_at();

CREATE FUNCTION app.order_total_for(p_customer bigint) RETURNS numeric
LANGUAGE sql STABLE AS $$
    SELECT COALESCE(sum(amount), 0) FROM app.orders WHERE customer_id = p_customer AND status = 'paid';
$$;

CREATE VIEW app.paid_orders AS
    SELECT o.id, c.email, o.amount
    FROM app.orders o JOIN app.customers c ON c.id = o.customer_id
    WHERE o.status = 'paid';

CREATE MATERIALIZED VIEW app.customer_totals AS
    SELECT c.id, c.email, COALESCE(sum(o.amount), 0) AS total
    FROM app.customers c LEFT JOIN app.orders o ON o.customer_id = c.id
    GROUP BY c.id, c.email;

INSERT INTO app.customers (email, meta) VALUES
    ('alice@example.com', '{"tier":"pro"}'),
    ('bob@example.com', '{"tier":"free"}');

INSERT INTO app.orders (customer_id, status, amount, note) VALUES
    (1, 'paid', 42.50, 'starter'),
    (1, 'paid', 17.25, 'addon'),
    (2, 'pending', 9.99, 'trial');

REFRESH MATERIALIZED VIEW app.customer_totals;
"""


def run_psql_and_gui_checks(runner: Runner, psql: ToolInfo | None, target: PgTarget) -> None:
    if not psql or not psql.available:
        runner.skip("psql", "meta_commands_and_gui_introspection", "psql not installed locally or in Docker container")
        return

    sec = tuple(runner.secrets_to_redact)
    if not runner.run("psql", "seed_fixture_schema", lambda: (
        run_psql_sql(psql, target, SEED_SCHEMA_SQL, secrets_to_redact=sec),
        "created app schema, enum, 2 tables, 2 indexes, 2 functions, trigger, view, matview",
    )[1]):
        return

    meta_checks: list[tuple[str, str, str]] = [
        ("meta_list_dbs", "\\l\n", "postgres"),
        ("meta_list_schemas", "\\dn+\n", "app"),
        ("meta_list_roles", "\\du+\n", "postgres"),
        ("meta_list_roles_dg", "\\dg+\n", "Superuser"),
        ("meta_list_tables", "\\dt+ app.*\n", "customers"),
        ("meta_describe_table_plus", "\\d+ app.orders\n", "idx_orders_customer"),
        ("meta_describe_table_fk_trig", "\\d+ app.orders\n", "trg_orders_touch"),
        ("meta_list_indexes", "\\di+ app.*\n", "idx_orders_paid"),
        ("meta_list_views", "\\dv+ app.*\n", "paid_orders"),
        ("meta_list_matviews", "\\dm+ app.*\n", "customer_totals"),
        ("meta_list_sequences", "\\ds+ app.*\n", "customers_id_seq"),
        ("meta_list_functions", "\\df+ app.*\n", "order_total_for"),
        ("meta_list_types", "\\dT+ app.*\n", "order_status"),
        ("meta_list_casts", "\\dC\n", "bigint"),
        ("meta_list_sys_table", "\\dS pg_class\n", "relname"),
        ("meta_list_extensions", "\\dx\n", "plpgsql"),
        ("meta_list_privileges", "\\dp app.customers\n", "customers"),
        ("meta_conninfo", "\\conninfo\n", "postgres"),
        ("meta_expanded_and_timing", "\\x on\n\\timing on\nSELECT count(*) AS n FROM app.orders;\n", "Time:"),
    ]
    for name, script, needle in meta_checks:
        def _do(s: str = script, nd: str = needle) -> str:
            r = run_psql_sql(psql, target, s, secrets_to_redact=sec)
            out = r.stdout.decode("utf-8", errors="replace")
            if nd not in out:
                raise AssertionError(f"expected {nd!r} in output, got: {out[:240]!r}")
            return f"matched {nd!r} ({len(out)}B)"
        runner.run("psql", name, _do)

    def _copy_roundtrip() -> str:
        out_csv = run_psql_sql(
            psql,
            target,
            "\\copy (SELECT id, email FROM app.customers ORDER BY id) TO STDOUT WITH (FORMAT csv)\n",
            secrets_to_redact=sec,
        ).stdout.decode("utf-8")
        lines = [ln for ln in out_csv.splitlines() if ln.strip()]
        assert len(lines) == 2 and "alice@example.com" in lines[0], out_csv
        script = (
            "CREATE TEMP TABLE copy_in_t (id bigint, email text);\n"
            "\\copy copy_in_t FROM STDIN WITH (FORMAT csv)\n"
            + out_csv
            + "\\.\n"
            "SELECT count(*) FROM copy_in_t;\n"
        )
        res = run_psql_sql(psql, target, script, tuples_only=True, unaligned=True, secrets_to_redact=sec)
        count = res.stdout.decode("utf-8").strip().splitlines()[-1]
        assert count == "2", f"expected 2 rows copied back, got {count!r}"
        return f"\\copy TO STDOUT + FROM STDIN round-tripped {count} CSV rows"

    runner.run("psql", "meta_copy_csv_roundtrip", _copy_roundtrip)

    # GUI client introspection queries matching DBeaver / pgAdmin catalog browsers.
    gui_queries: list[tuple[str, str, str]] = [
        (
            "gui_pgadmin_databases",
            """
            SELECT d.datname, pg_catalog.pg_get_userbyid(d.datdba) AS owner,
                   pg_catalog.pg_encoding_to_char(d.encoding) AS encoding,
                   t.spcname AS tablespace,
                   pg_catalog.pg_database_size(d.oid) AS size_bytes
            FROM pg_catalog.pg_database d
            JOIN pg_catalog.pg_tablespace t ON t.oid = d.dattablespace
            WHERE d.datname = current_database();
            """,
            "postgres",
        ),
        (
            "gui_dbeaver_namespaces",
            """
            SELECT n.oid, n.nspname, pg_catalog.pg_get_userbyid(n.nspowner) AS owner,
                   pg_catalog.obj_description(n.oid, 'pg_namespace') AS description
            FROM pg_catalog.pg_namespace n
            WHERE n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'
            ORDER BY n.nspname;
            """,
            "app",
        ),
        (
            "gui_dbeaver_tables_and_stats",
            """
            SELECT c.oid, n.nspname, c.relname, c.relkind, c.reltuples,
                   pg_catalog.pg_get_userbyid(c.relowner) AS owner,
                   pg_catalog.obj_description(c.oid, 'pg_class') AS comment,
                   c.relrowsecurity, c.relpersistence
            FROM pg_catalog.pg_class c
            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = 'app' AND c.relkind IN ('r','v','m','S')
            ORDER BY c.relkind, c.relname;
            """,
            "Customer records",
        ),
        (
            "gui_dbeaver_columns_detail",
            """
            SELECT a.attnum, a.attname,
                   pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
                   a.attnotnull, a.attidentity, a.attgenerated,
                   pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_expr,
                   pg_catalog.col_description(a.attrelid, a.attnum) AS comment
            FROM pg_catalog.pg_attribute a
            LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
            WHERE a.attrelid = 'app.customers'::regclass AND a.attnum > 0 AND NOT a.attisdropped
            ORDER BY a.attnum;
            """,
            "Unique contact email",
        ),
        (
            "gui_pgadmin_constraints",
            """
            SELECT con.conname, con.contype,
                   pg_catalog.pg_get_constraintdef(con.oid, true) AS definition
            FROM pg_catalog.pg_constraint con
            JOIN pg_catalog.pg_class c ON c.oid = con.conrelid
            JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = 'app' AND c.relname = 'orders'
            ORDER BY con.contype, con.conname;
            """,
            "FOREIGN KEY",
        ),
        (
            "gui_dbeaver_indexes",
            """
            SELECT i.relname AS index_name, am.amname AS method, ix.indisunique, ix.indisprimary,
                   pg_catalog.pg_get_indexdef(ix.indexrelid) AS indexdef
            FROM pg_catalog.pg_index ix
            JOIN pg_catalog.pg_class t ON t.oid = ix.indrelid
            JOIN pg_catalog.pg_class i ON i.oid = ix.indexrelid
            JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
            JOIN pg_catalog.pg_am am ON am.oid = i.relam
            WHERE n.nspname = 'app' AND t.relname = 'orders'
            ORDER BY i.relname;
            """,
            "btree",
        ),
        (
            "gui_dbeaver_functions",
            """
            SELECT p.proname, l.lanname,
                   pg_catalog.pg_get_function_identity_arguments(p.oid) AS args,
                   pg_catalog.pg_get_function_result(p.oid) AS result_type,
                   p.provolatile
            FROM pg_catalog.pg_proc p
            JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
            JOIN pg_catalog.pg_language l ON l.oid = p.prolang
            WHERE n.nspname = 'app'
            ORDER BY p.proname;
            """,
            "order_total_for",
        ),
        (
            "gui_pgadmin_roles_and_memberships",
            """
            SELECT r.rolname, r.rolsuper, r.rolcanlogin, r.rolcreatedb,
                   ARRAY(
                     SELECT g.rolname FROM pg_catalog.pg_auth_members m
                     JOIN pg_catalog.pg_roles g ON g.oid = m.roleid
                     WHERE m.member = r.oid
                   ) AS member_of
            FROM pg_catalog.pg_roles r
            WHERE r.rolname = 'postgres';
            """,
            "postgres",
        ),
        (
            "gui_dbeaver_enums_and_triggers",
            """
            SELECT t.typname, e.enumlabel
            FROM pg_catalog.pg_type t
            JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
            JOIN pg_catalog.pg_enum e ON e.enumtypid = t.oid
            WHERE n.nspname = 'app'
            ORDER BY e.enumsortorder;
            SELECT tgname, pg_catalog.pg_get_triggerdef(oid)
            FROM pg_catalog.pg_trigger
            WHERE tgrelid = 'app.orders'::regclass AND NOT tgisinternal;
            """,
            "trg_orders_touch",
        ),
        (
            "gui_pgadmin_extensions_and_activity",
            """
            SELECT extname, extversion FROM pg_catalog.pg_extension ORDER BY extname;
            SELECT count(*) AS avail FROM pg_catalog.pg_available_extensions;
            SELECT pid, state, query FROM pg_catalog.pg_stat_activity WHERE pid = pg_backend_pid();
            SELECT locktype, mode, granted FROM pg_catalog.pg_locks LIMIT 5;
            SELECT name, setting FROM pg_catalog.pg_settings WHERE name IN ('server_version', 'max_connections');
            """,
            "server_version",
        ),
        (
            "gui_dbeaver_stats_and_views",
            """
            SELECT relname, seq_scan, n_live_tup FROM pg_catalog.pg_stat_user_tables WHERE schemaname = 'app';
            SELECT relname, heap_blks_read, heap_blks_hit FROM pg_catalog.pg_statio_user_tables WHERE schemaname = 'app';
            SELECT relname, indexrelname, idx_scan FROM pg_catalog.pg_stat_user_indexes WHERE schemaname = 'app';
            SELECT tablename FROM pg_catalog.pg_tables WHERE schemaname = 'app';
            SELECT viewname FROM pg_catalog.pg_views WHERE schemaname = 'app';
            SELECT matviewname FROM pg_catalog.pg_matviews WHERE schemaname = 'app';
            SELECT indexname FROM pg_catalog.pg_indexes WHERE schemaname = 'app';
            SELECT * FROM pg_catalog.pg_policies;
            SELECT * FROM pg_catalog.pg_rules LIMIT 5;
            """,
            "paid_orders",
        ),
        (
            "gui_pgadmin_replication_and_metadata",
            """
            SELECT * FROM pg_catalog.pg_publication;
            SELECT * FROM pg_catalog.pg_publication_tables;
            SELECT * FROM pg_catalog.pg_replication_slots;
            SELECT * FROM pg_catalog.pg_event_trigger;
            SELECT count(*) FROM pg_catalog.pg_depend;
            SELECT count(*) FROM pg_catalog.pg_shdepend;
            SELECT count(*) FROM pg_catalog.pg_rewrite;
            SELECT count(*) FROM pg_catalog.pg_collation;
            SELECT count(*) FROM pg_catalog.pg_ts_config;
            SELECT count(*) FROM pg_catalog.pg_inherits;
            SELECT datname, datistemplate, datallowconn, datconnlimit, datcollate, datctype FROM pg_catalog.pg_database WHERE datname = current_database();
            SELECT name, category, vartype, enumvals, unit, short_desc FROM pg_catalog.pg_settings WHERE name = 'max_connections';
            SELECT amname FROM pg_catalog.pg_am;
            SELECT count(*) FROM pg_catalog.pg_opclass;
            """,
            "max_connections",
        ),
    ]
    for name, sql, needle in gui_queries:
        def _run_q(q: str = sql, nd: str = needle) -> str:
            r = run_psql_sql(psql, target, q, tuples_only=True, unaligned=True, secrets_to_redact=sec)
            out = r.stdout.decode("utf-8", errors="replace")
            if nd not in out:
                raise AssertionError(f"expected {nd!r} in query output, got: {out[:240]!r}")
            rows = [ln for ln in out.splitlines() if ln.strip()]
            return f"{len(rows)} rows (matched {nd!r})"
        runner.run("gui_introspection", name, _run_q)


def run_dump_and_dumpall_checks(
    runner: Runner,
    pg_dumpall: ToolInfo | None,
    pg_dump: ToolInfo | None,
    pg_restore: ToolInfo | None,
    psql: ToolInfo | None,
    src_target: PgTarget,
    bin_path: str | None,
    bind_host: str,
) -> None:
    sec = tuple(runner.secrets_to_redact)
    if not (psql and psql.available):
        runner.skip("pg_dumpall", "suite", "psql not available")
        return

    # Setup roles, configs, passwords, grants, memberships, domain, partition, and a second database on source.
    reader_pw = secrets.token_hex(12)
    runner.add_secret(reader_pw)
    sec = tuple(runner.secrets_to_redact)
    setup_globals_sql = f"""
    CREATE ROLE app_group NOLOGIN;
    CREATE ROLE app_reader LOGIN NOINHERIT CREATEDB PASSWORD '{reader_pw}';
    ALTER ROLE app_reader SET search_path = app, public;
    ALTER ROLE app_reader SET statement_timeout = '5s';
    GRANT app_group TO app_reader;
    GRANT USAGE ON SCHEMA app TO app_group;
    GRANT SELECT ON app.customers, app.orders, app.paid_orders TO app_group;
    GRANT INSERT, UPDATE ON app.orders TO app_reader;
    GRANT EXECUTE ON FUNCTION app.order_total_for(bigint) TO app_group;
    ALTER DEFAULT PRIVILEGES IN SCHEMA app GRANT SELECT ON TABLES TO app_group;
    CREATE DOMAIN app.pos_int AS integer CHECK (VALUE > 0);
    CREATE TABLE app.events (id int NOT NULL, day date NOT NULL) PARTITION BY RANGE (day);
    CREATE TABLE app.events_2026 PARTITION OF app.events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
    INSERT INTO app.events VALUES (1, '2026-06-01');
    """
    runner.run("pg_dumpall", "seed_roles_and_grants", lambda: (
        run_psql_sql(psql, src_target, setup_globals_sql, secrets_to_redact=sec),
        "created roles+SCRAM pw+configs, default privileges, domain, partitioned table",
    )[1])

    def _create_second_db() -> str:
        run_psql_sql(psql, src_target, "CREATE DATABASE app_extra;\n", secrets_to_redact=sec)
        run_psql_sql(psql, src_target, "ALTER DATABASE app_extra SET work_mem = '8MB';\n", secrets_to_redact=sec)
        run_psql_sql(
            psql,
            src_target,
            "CREATE TABLE public.extra_items (id serial PRIMARY KEY, name text NOT NULL);\n"
            "INSERT INTO public.extra_items (name) VALUES ('one'), ('two');\n"
            "GRANT SELECT ON public.extra_items TO app_group;\n",
            database="app_extra",
            secrets_to_redact=sec,
        )
        return "created app_extra (with work_mem GUC), public.extra_items (2 rows), grant to app_group"

    extra_db_ok = runner.run("pg_dumpall", "seed_second_database", _create_second_db)

    if extra_db_ok:
        runner.run("psql", "meta_list_dbs_plus_multi_db", lambda: (
            run_psql_sql(psql, src_target, "\\l+\n", secrets_to_redact=sec),
            "\\l+ succeeded with multiple databases",
        )[1])
        runner.run("psql", "meta_list_tablespaces_plus_multi_db", lambda: (
            run_psql_sql(psql, src_target, "\\db+\n", secrets_to_redact=sec),
            "\\db+ succeeded with multiple databases",
        )[1])
        runner.run("psql", "meta_describe_partitioned_and_domains", lambda: (
            (lambda out: (
                out if ("RANGE (day)" in out and "pos_int" in out) else (_ for _ in ()).throw(AssertionError(out[:300])),
                f"\\d+ app.events + \\dD app.* matched ({len(out)}B)",
            )[1])(run_psql_sql(psql, src_target, "\\d+ app.events\n\\dD app.*\n", secrets_to_redact=sec).stdout.decode("utf-8", errors="replace"))
        ))
        runner.run("gui_introspection", "gui_partition_keydef", lambda: (
            (lambda out: (
                f"pg_get_partkeydef={out.strip()!r}" if "RANGE (day)" in out else (_ for _ in ()).throw(AssertionError(out[:200]))
            ))(run_psql_sql(
                psql, src_target,
                "SELECT pg_get_partkeydef(partrelid) FROM pg_catalog.pg_partitioned_table;",
                tuples_only=True, unaligned=True, secrets_to_redact=sec,
            ).stdout.decode("utf-8", errors="replace"))
        ))

    if pg_dumpall and pg_dumpall.available:
        def _globals_only() -> str:
            r = exec_tool(pg_dumpall, src_target, ["--globals-only", "--no-role-passwords"], secrets_to_redact=sec)
            sql = r.stdout.decode("utf-8", errors="replace")
            for needle in ("CREATE ROLE app_group", "CREATE ROLE app_reader", "GRANT app_group TO app_reader", "statement_timeout"):
                if needle not in sql:
                    raise AssertionError(f"missing {needle!r} in globals dump ({len(sql)}B)")
            return f"globals-only dump {len(sql)}B contains roles, membership, and role config"

        runner.run("pg_dumpall", "globals_only_dump", _globals_only)

        def _full_dump_and_restore() -> tuple[str, dict[str, Any]]:
            # Include role passwords to verify SCRAM-SHA-256 verifier round-trip.
            dump_res = exec_tool(pg_dumpall, src_target, [], secrets_to_redact=sec)
            dump_sql = dump_res.stdout.decode("utf-8", errors="replace")
            for needle in ("CREATE TABLE app.customers", "SCRAM-SHA-256", "ATTACH PARTITION", "CREATE DOMAIN app.pos_int", "DEFAULT PRIVILEGES"):
                if needle not in dump_sql:
                    raise AssertionError(f"full dump missing {needle!r}")
            if extra_db_ok and "CREATE DATABASE app_extra" not in dump_sql:
                raise AssertionError("full dump missing CREATE DATABASE app_extra")

            if not bin_path:
                return f"dump produced {len(dump_sql)}B (restore skipped: no --pgarbor-bin)", {"dump_bytes": len(dump_sql)}

            # Match source's ephemeral superuser password so psql's `\connect app_extra` stays authenticated
            # after restoring `ALTER ROLE postgres ... PASSWORD '<src_scram_verifier>'` (same as PG 18.7).
            with PgArborServer(
                bin_path,
                bind_host=bind_host,
                label="dumpall_dst",
                password=src_target.password,
            ) as dst_target:
                runner.add_secret(dst_target.password)
                dst_sec = tuple(runner.secrets_to_redact)
                restore_res = run_psql_sql(
                    psql,
                    dst_target,
                    dump_sql,
                    on_error_stop=False,
                    timeout=120,
                    check=False,
                    secrets_to_redact=dst_sec,
                )
                stderr_txt = redact_secrets(restore_res.stderr.decode("utf-8", errors="replace"), dst_sec)
                err_lines = [ln for ln in stderr_txt.splitlines() if "ERROR:" in ln or "FATAL:" in ln]
                expected_bootstrap = [ln for ln in err_lines if 'role "postgres" already exists' in ln]
                unexpected_errs = [ln for ln in err_lines if ln not in expected_bootstrap]

                # Verify roles, grants, memberships, primary DB data, partitions, and secondary DB data.
                roles_out = run_psql_sql(
                    psql, dst_target,
                    "SELECT rolname FROM pg_roles WHERE rolname IN ('app_group','app_reader') ORDER BY rolname;",
                    tuples_only=True, unaligned=True, check=False, secrets_to_redact=dst_sec,
                ).stdout.decode("utf-8").strip().splitlines()
                assert roles_out == ["app_group", "app_reader"], f"roles after restore: {roles_out!r}; errs={err_lines[:5]}"

                priv_out = run_psql_sql(
                    psql, dst_target,
                    "SELECT has_table_privilege('app_group', 'app.customers', 'SELECT'), "
                    "has_table_privilege('app_reader', 'app.orders', 'INSERT');",
                    tuples_only=True, unaligned=True, check=False, secrets_to_redact=dst_sec,
                ).stdout.decode("utf-8").strip()
                assert priv_out == "t|t", f"grants after restore: {priv_out!r}; errs={err_lines[:5]}"

                cnt_out = run_psql_sql(
                    psql, dst_target,
                    "SELECT (SELECT count(*) FROM app.orders), (SELECT count(*) FROM app.events);",
                    tuples_only=True, unaligned=True, check=False, secrets_to_redact=dst_sec,
                ).stdout.decode("utf-8").strip()
                assert cnt_out == "3|1", f"orders|events count after restore: {cnt_out!r}; errs={err_lines[:5]}"

                member_out = run_psql_sql(
                    psql, dst_target,
                    "SELECT count(*) FROM pg_auth_members m "
                    "JOIN pg_roles g ON g.oid = m.roleid "
                    "JOIN pg_roles u ON u.oid = m.member "
                    "WHERE g.rolname = 'app_group' AND u.rolname = 'app_reader';",
                    tuples_only=True, unaligned=True, check=False, secrets_to_redact=dst_sec,
                ).stdout.decode("utf-8").strip()
                assert member_out == "1", f"membership count after restore: {member_out!r}; errs={err_lines[:5]}"

                # Verify SCRAM-SHA-256 login as restored app_reader role!
                reader_target = PgTarget(
                    host=dst_target.host,
                    port=dst_target.port,
                    user="app_reader",
                    database="postgres",
                    password=reader_pw,
                )
                reader_out = run_psql_sql(
                    psql, reader_target,
                    "SELECT current_user, current_setting('statement_timeout');",
                    tuples_only=True, unaligned=True, secrets_to_redact=dst_sec,
                ).stdout.decode("utf-8").strip()
                assert reader_out == "app_reader|5s", f"restored SCRAM login/GUC mismatch: {reader_out!r}"

                extra_cnt = ""
                if extra_db_ok:
                    extra_cnt = run_psql_sql(
                        psql, dst_target,
                        "SELECT count(*) FROM public.extra_items;",
                        database="app_extra",
                        tuples_only=True, unaligned=True, check=False, secrets_to_redact=dst_sec,
                    ).stdout.decode("utf-8").strip()
                    assert extra_cnt == "2", f"app_extra.public.extra_items count: {extra_cnt!r}; errs={err_lines[:5]}"

                meta = {
                    "dump_bytes": len(dump_sql),
                    "expected_bootstrap_errors": expected_bootstrap,
                    "unexpected_error_lines": unexpected_errs[:10],
                    "extra_db_rows": extra_cnt,
                    "restored_scram_login": reader_out,
                }
                if unexpected_errs:
                    raise RuntimeError(
                        f"data restored BUT psql emitted {len(unexpected_errs)} unexpected ERROR line(s): "
                        f"{' | '.join(unexpected_errs[:3])}"
                    )
                note = f"{len(expected_bootstrap)} expected PG bootstrap-role notice" if expected_bootstrap else "0 ERROR lines"
                return (
                    f"full round-trip ({len(dump_sql)}B, {note}; roles+SCRAM login+GUC+membership+grants+partition+2 DBs OK)",
                    meta,
                )

        runner.run("pg_dumpall", "full_roundtrip_into_fresh_pgarbor", _full_dump_and_restore)
    else:
        runner.skip("pg_dumpall", "globals_only_dump", "pg_dumpall not installed")
        runner.skip("pg_dumpall", "full_roundtrip_into_fresh_pgarbor", "pg_dumpall not installed")

    # Also test pg_dump / pg_restore formats (-Fc and -Ft) against fresh PGArbor.
    if pg_dump and pg_dump.available and pg_restore and pg_restore.available and bin_path:
        for fmt_flag, fmt_name in [("-Fc", "custom"), ("-Ft", "tar")]:
            def _fmt_rt(flag: str = fmt_flag, fname: str = fmt_name) -> str:
                archive = exec_tool(
                    pg_dump, src_target, [flag, "--no-owner", "--no-privileges", "-n", "app"], secrets_to_redact=sec
                ).stdout
                with PgArborServer(bin_path, bind_host=bind_host, label=f"restore_{fname}") as dst_target:
                    runner.add_secret(dst_target.password)
                    dst_sec = tuple(runner.secrets_to_redact)
                    run_psql_sql(psql, dst_target, "SELECT 1;", secrets_to_redact=dst_sec)
                    exec_tool(
                        pg_restore,
                        dst_target,
                        ["--no-owner", "--no-privileges", "--exit-on-error", "-d", "postgres"],
                        stdin_bytes=archive,
                        timeout=120,
                        secrets_to_redact=dst_sec,
                    )
                    cnt = run_psql_sql(
                        psql, dst_target,
                        "SELECT count(*) FROM app.orders;",
                        tuples_only=True, unaligned=True, secrets_to_redact=dst_sec,
                    ).stdout.decode("utf-8").strip()
                    assert cnt == "3", f"expected 3 orders after {fname} restore, got {cnt!r}"
                return f"pg_dump {flag} ({len(archive)}B) -> pg_restore --exit-on-error verified (3 orders)"

            runner.run("pg_dump", f"roundtrip_{fmt_name}_format", _fmt_rt)
    else:
        runner.skip("pg_dump", "roundtrip_formats", "pg_dump/pg_restore or --pgarbor-bin not available")


def run_pgbench_suite(
    runner: Runner,
    pgbench: ToolInfo | None,
    psql: ToolInfo | None,
    bin_path: str | None,
    existing_target: PgTarget | None,
    bind_host: str,
    scale: int,
    seconds: int,
    durable_txns: int,
) -> None:
    if not pgbench or not pgbench.available:
        runner.skip("pgbench", "smoke_fast_and_durable", "pgbench not installed locally or in Docker container")
        return

    def _run_against_target(label: str, target: PgTarget, mode_desc: str, *, txns: int | None, select_only: bool = False) -> tuple[str, dict[str, Any]]:
        sec = tuple(runner.secrets_to_redact)
        init_res = exec_tool(pgbench, target, ["-i", "-s", str(scale)], timeout=120, secrets_to_redact=sec)
        init_txt = init_res.stdout.decode("utf-8", errors="replace") + init_res.stderr.decode("utf-8", errors="replace")
        run_args = ["-c", "2" if txns is not None else "4", "-j", "2", "-r"]
        if select_only:
            run_args.append("-S")
        if txns is not None:
            run_args.extend(["-t", str(txns)])
        else:
            run_args.extend(["-T", str(seconds)])
        bench_res = exec_tool(pgbench, target, run_args, timeout=120, secrets_to_redact=sec)
        out = bench_res.stdout.decode("utf-8", errors="replace") + "\n" + bench_res.stderr.decode("utf-8", errors="replace")
        metrics = parse_pgbench_output(out)
        metrics["mode"] = mode_desc
        metrics["init_tail"] = init_txt.strip().splitlines()[-1] if init_txt.strip() else ""
        if metrics.get("failed_transactions", 0) != 0:
            raise AssertionError(f"pgbench reported failed_transactions={metrics['failed_transactions']}")
        if psql and psql.available and not select_only:
            verify = run_psql_sql(
                psql, target,
                "SELECT (SELECT count(*) FROM pgbench_accounts), (SELECT sum(abalance) FROM pgbench_accounts), "
                "(SELECT sum(bbalance) FROM pgbench_branches), (SELECT sum(tbalance) FROM pgbench_tellers);",
                tuples_only=True, unaligned=True, secrets_to_redact=sec,
            ).stdout.decode("utf-8").strip()
            parts = verify.split("|")
            assert len(parts) == 4 and parts[0] == str(scale * 100_000), f"unexpected pgbench verify: {verify!r}"
            assert parts[1] == parts[2] == parts[3], f"TPC-B balance invariant broken: {verify!r}"
            metrics["balance_invariant"] = verify
        tps = metrics.get("tps", "?")
        lat = metrics.get("latency_avg_ms", "?")
        tx = metrics.get("transactions_processed", "?")
        return f"[{mode_desc}] tx={tx}, tps={tps}, avg_lat={lat}ms", metrics

    if bin_path:
        with PgArborServer(bin_path, bind_host=bind_host, fsync="off", synchronous_commit="off", label="pgbench_fast") as tgt:
            runner.add_secret(tgt.password)
            if runner.run(
                "pgbench",
                "tpcb_fsync_off_smoke",
                lambda: _run_against_target("fast", tgt, "fsync=off,synchronous_commit=off", txns=None),
            ):
                sec = tuple(runner.secrets_to_redact)
                runner.run(
                    "pgbench",
                    "select_only_fsync_off_smoke",
                    lambda: (lambda r: (
                        f"[fsync=off,synchronous_commit=off,select-only] tx={r[1].get('transactions_processed')}, "
                        f"tps={r[1].get('tps')}, avg_lat={r[1].get('latency_avg_ms')}ms",
                        r[1],
                    ))((
                        out := exec_tool(pgbench, tgt, ["-S", "-c", "4", "-j", "2", "-T", str(max(2, seconds - 1)), "-r"], timeout=120, secrets_to_redact=sec),
                        parse_pgbench_output(out.stdout.decode("utf-8", errors="replace") + "\n" + out.stderr.decode("utf-8", errors="replace")),
                    )),
                )
                for proto in ("simple", "extended", "prepared"):
                    def _run_proto(p: str = proto) -> tuple[str, dict[str, Any]]:
                        out = exec_tool(pgbench, tgt, ["-M", p, "-c", "2", "-j", "2", "-t", "50", "-r"], timeout=120, secrets_to_redact=sec)
                        m = parse_pgbench_output(out.stdout.decode("utf-8", errors="replace") + "\n" + out.stderr.decode("utf-8", errors="replace"))
                        m["protocol"] = p
                        m["mode"] = "fsync=off,synchronous_commit=off"
                        if m.get("failed_transactions", 0) != 0:
                            raise AssertionError(f"pgbench -M {p} failed_transactions={m['failed_transactions']}")
                        return (
                            f"[fsync=off,synchronous_commit=off,-M {p}] tx={m.get('transactions_processed')}, "
                            f"tps={m.get('tps')}, avg_lat={m.get('latency_avg_ms')}ms",
                            m,
                        )
                    runner.run("pgbench", f"tpcb_protocol_{proto}_fsync_off", _run_proto)

        with PgArborServer(bin_path, bind_host=bind_host, fsync="on", synchronous_commit="on", label="pgbench_durable") as tgt:
            runner.add_secret(tgt.password)
            runner.run(
                "pgbench",
                "tpcb_fsync_on_smoke",
                lambda: _run_against_target("durable", tgt, "fsync=on,synchronous_commit=on", txns=durable_txns),
            )
    elif existing_target:
        runner.run(
            "pgbench",
            "tpcb_existing_dsn_smoke",
            lambda: _run_against_target("dsn", existing_target, "caller-configured durability", txns=None),
        )


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Real-world CLI, pg_dumpall, pgbench & GUI introspection drop-in matrix")
    p.add_argument("--pgarbor-bin", help="Path to pgarbor binary to launch ephemeral servers with")
    p.add_argument("--pgarbor-dsn", help="Existing live PGArbor DSN (optional alternative to --pgarbor-bin)")
    p.add_argument(
        "--docker-pg-container",
        default=None,
        help="Existing Docker container to invoke psql/pg_dump/pg_dumpall/pg_restore/pgbench from if missing on host ('' disables)",
    )
    p.add_argument("--pgbench-scale", type=int, default=1, help="pgbench scale factor (default: 1)")
    p.add_argument("--pgbench-seconds", type=int, default=3, help="pgbench fast-mode duration seconds (default: 3)")
    p.add_argument("--durable-txns", type=int, default=20, help="pgbench fsync=on transactions per client (default: 20)")
    p.add_argument("--json", action="store_true", help="Emit JSON report to stdout")
    p.add_argument("--json-out", help="Write JSON report to this path")
    p.add_argument("--self-test", action="store_true", help="Run hermetic unit tests and exit")
    return p.parse_args(argv)


def run_self_tests() -> int:
    class SelfTests(unittest.TestCase):
        def test_parse_pgbench_output(self) -> None:
            sample = (
                "scaling factor: 1\n"
                "number of clients: 4\n"
                "number of threads: 2\n"
                "duration: 3 s\n"
                "number of transactions actually processed: 1234/1234\n"
                "number of failed transactions: 0 (0.000%)\n"
                "latency average = 9.721 ms\n"
                "tps = 411.523412 (without initial connection time)\n"
            )
            m = parse_pgbench_output(sample)
            self.assertEqual(m["scaling_factor"], 1)
            self.assertEqual(m["clients"], 4)
            self.assertEqual(m["threads"], 2)
            self.assertEqual(m["transactions_processed"], 1234)
            self.assertEqual(m["failed_transactions"], 0)
            self.assertAlmostEqual(m["latency_avg_ms"], 9.721)
            self.assertAlmostEqual(m["tps"], 411.523412)

        def test_redact_secrets(self) -> None:
            raw = "err postgresql://postgres:s3cr3t@127.0.0.1:5432/postgres PGPASSWORD=tokval tok2"
            clean = redact_secrets(raw, ("tok2",))
            self.assertNotIn("s3cr3t", clean)
            self.assertNotIn("tokval", clean)
            self.assertNotIn("tok2", clean)
            self.assertIn("<redacted>", clean)

        def test_build_docker_cmd_no_password_in_argv(self) -> None:
            tool = ToolInfo(name="pg_dumpall", available=True, source="docker:pgarbor-oracle-187", container="pgarbor-oracle-187")
            tgt = PgTarget(host="127.0.0.1", port=55555, user="postgres", database="postgres", password="supersecretvalue")
            cmd, env = build_tool_cmd(tool, ["--globals-only"], tgt, interactive=True)
            self.assertNotIn("supersecretvalue", " ".join(cmd))
            self.assertNotIn("-d", cmd)  # pg_dumpall does not take -d
            self.assertIn("host.docker.internal", cmd)
            self.assertEqual(env["PGPASSWORD"], "supersecretvalue")

        def test_parse_dsn(self) -> None:
            t = parse_dsn("postgresql://alice:pw@10.0.0.5:5439/mydb")
            self.assertEqual((t.host, t.port, t.user, t.database, t.password), ("10.0.0.5", 5439, "alice", "mydb", "pw"))

        def test_summarize_results(self) -> None:
            s = summarize_results([
                CheckResult("a", "1", "PASS", "ok"),
                CheckResult("a", "2", "FAIL", "bad"),
                CheckResult("a", "3", "SKIP", "missing"),
            ])
            self.assertEqual(s, {"passed": 1, "failed": 1, "skipped": 1, "total": 3})

        def test_parse_args(self) -> None:
            ns = parse_args(["--pgarbor-bin", "/x/pgarbor", "--json", "--pgbench-scale", "2"])
            self.assertEqual(ns.pgarbor_bin, "/x/pgarbor")
            self.assertTrue(ns.json)
            self.assertEqual(ns.pgbench_scale, 2)

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SelfTests)
    res = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if res.wasSuccessful() else 1


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_tests()

    if not args.pgarbor_bin and not args.pgarbor_dsn:
        print("error: pass --pgarbor-bin or --pgarbor-dsn (or --self-test)", file=sys.stderr)
        return 2

    docker_container = detect_docker_pg_container(args.docker_pg_container)
    tools = {
        name: _probe_host_or_docker(name, docker_container)
        for name in ("psql", "pg_dump", "pg_dumpall", "pg_restore", "pgbench")
    }
    using_docker = any(t.source.startswith("docker:") for t in tools.values())
    bind_host = "0.0.0.0" if using_docker else "127.0.0.1"

    pgarbor_version = None
    if args.pgarbor_bin:
        try:
            vr = subprocess.run([args.pgarbor_bin, "--version"], capture_output=True, text=True, timeout=5)
            pgarbor_version = normalize_version(vr.stdout or vr.stderr)
        except (OSError, subprocess.SubprocessError):
            pgarbor_version = None

    external_probe = probe_external_tools()
    runner = Runner(quiet=args.json)

    if not args.json:
        print(f"PGArbor: {pgarbor_version or args.pgarbor_dsn}")
        print(f"Docker PG tool container: {docker_container or 'none'}")
        for t in tools.values():
            print(f"  tool {t.name:11s}: {t.source:28s} {t.version or ''}")
        print("", flush=True)

    if args.pgarbor_bin:
        with PgArborServer(args.pgarbor_bin, bind_host=bind_host, fsync="off", synchronous_commit="off", label="main") as target:
            runner.add_secret(target.password)
            run_psql_and_gui_checks(runner, tools["psql"], target)
            run_dump_and_dumpall_checks(
                runner,
                tools["pg_dumpall"],
                tools["pg_dump"],
                tools["pg_restore"],
                tools["psql"],
                target,
                args.pgarbor_bin,
                bind_host,
            )
        run_pgbench_suite(
            runner,
            tools["pgbench"],
            tools["psql"],
            args.pgarbor_bin,
            None,
            bind_host,
            args.pgbench_scale,
            args.pgbench_seconds,
            args.durable_txns,
        )
    else:
        target = parse_dsn(args.pgarbor_dsn)
        runner.add_secret(target.password)
        run_psql_and_gui_checks(runner, tools["psql"], target)
        run_dump_and_dumpall_checks(
            runner,
            tools["pg_dumpall"],
            tools["pg_dump"],
            tools["pg_restore"],
            tools["psql"],
            target,
            None,
            bind_host,
        )
        run_pgbench_suite(
            runner,
            tools["pgbench"],
            tools["psql"],
            None,
            target,
            bind_host,
            args.pgbench_scale,
            args.pgbench_seconds,
            args.durable_txns,
        )

    summary = summarize_results(runner.results)
    report = {
        "pgarbor_version": pgarbor_version,
        "docker_pg_container": docker_container,
        "pg_tools": {k: asdict(v) for k, v in tools.items()},
        "external_tools": external_probe,
        "summary": summary,
        "results": [asdict(r) for r in runner.results],
    }

    if args.json_out:
        Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(
            f"\nSUMMARY: {summary['passed']} passed, {summary['failed']} failed, "
            f"{summary['skipped']} skipped (total {summary['total']})"
        )
        skipped_ext = [e["tool"] for e in external_probe if e["status"] == "SKIP"]
        if skipped_ext:
            print(f"SKIPPED (not installed/cached locally): {', '.join(skipped_ext)}")

    return 1 if summary["failed"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
