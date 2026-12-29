#!/usr/bin/env python3
"""Validate Dockerfile.postgres-dropin statically and optionally run a live Docker E2E suite."""
from __future__ import annotations

import argparse
import json
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_DOCKERFILE = REPO_ROOT / "Dockerfile.postgres-dropin"


def parse_dockerfile_instructions(text: str) -> tuple[list[str], list[tuple[str, str]]]:
    """Return (comment_lines, instructions) with backslash line continuations joined."""
    comments: list[str] = []
    instructions: list[tuple[str, str]] = []
    buf = ""
    for raw in text.splitlines():
        stripped = raw.strip()
        if not buf and stripped.startswith("#"):
            comments.append(stripped)
            continue
        if not buf and not stripped:
            continue
        if stripped.endswith("\\"):
            buf += stripped[:-1] + " "
            continue
        buf += stripped
        parts = buf.split(None, 1)
        if parts:
            op = parts[0].upper()
            arg = parts[1].strip() if len(parts) > 1 else ""
            instructions.append((op, arg))
        buf = ""
    if buf.strip():
        parts = buf.strip().split(None, 1)
        instructions.append((parts[0].upper(), parts[1].strip() if len(parts) > 1 else ""))
    return comments, instructions


def _parse_env_keys(env_arg: str) -> set[str]:
    keys: set[str] = set()
    # Support both `ENV KEY=val KEY2=val2` and legacy `ENV KEY val`.
    if "=" in env_arg:
        for match in re.finditer(r"(?:^|\s)([A-Za-z_][A-Za-z0-9_]*)=", env_arg):
            keys.add(match.group(1))
    else:
        parts = env_arg.split(None, 1)
        if parts:
            keys.add(parts[0])
    return keys


def _parse_entrypoint(arg: str) -> list[str] | str:
    stripped = arg.strip()
    if stripped.startswith("["):
        parsed = json.loads(stripped)
        if isinstance(parsed, list):
            return [str(x) for x in parsed]
    return stripped


def check_dockerfile(path: Path) -> list[str]:
    """Validate Dockerfile.postgres-dropin contract; return list of failure messages."""
    if not path.is_file():
        return [f"Dockerfile not found: {path}"]
    text = path.read_text(encoding="utf-8")
    return check_dockerfile_text(text)


def check_dockerfile_text(text: str) -> list[str]:
    comments, instructions = parse_dockerfile_instructions(text)
    errors: list[str] = []

    # Split into build stages so runtime invariants (USER, HEALTHCHECK, ENTRYPOINT)
    # are checked on the final stage.
    stages: list[list[tuple[str, str]]] = []
    current: list[tuple[str, str]] = []
    for op, arg in instructions:
        if op == "FROM":
            if current:
                stages.append(current)
            current = [(op, arg)]
        else:
            current.append((op, arg))
    if current:
        stages.append(current)

    if not stages:
        return ["Dockerfile contains no FROM stage"]

    final_stage = stages[-1]
    all_text = text

    # 1. EXPOSE 5432
    exposed_ports: set[str] = set()
    for op, arg in final_stage:
        if op == "EXPOSE":
            for token in arg.split():
                exposed_ports.add(token.split("/", 1)[0])
    if "5432" not in exposed_ports:
        errors.append("Final stage must EXPOSE 5432")

    # 2. ENV PGDATA
    env_keys: set[str] = set()
    for op, arg in final_stage:
        if op == "ENV":
            env_keys.update(_parse_env_keys(arg))
    if "PGDATA" not in env_keys:
        errors.append("Final stage must set ENV PGDATA")

    # 3. Support for POSTGRES_USER / POSTGRES_PASSWORD / POSTGRES_DB
    declared_contract = "\n".join(comments) + "\n" + "\n".join(arg for op, arg in final_stage if op == "ENV")
    for var in ("POSTGRES_USER", "POSTGRES_PASSWORD", "POSTGRES_DB"):
        if var not in env_keys and var not in declared_contract:
            errors.append(f"Dockerfile must declare support for {var} (ENV or contract header)")

    # 4. /docker-entrypoint-initdb.d
    if "/docker-entrypoint-initdb.d" not in all_text:
        errors.append("Dockerfile must prepare /docker-entrypoint-initdb.d")

    # 5. HEALTHCHECK
    if not any(op == "HEALTHCHECK" and arg.upper() != "NONE" for op, arg in final_stage):
        errors.append("Final stage must define a HEALTHCHECK instruction")

    # 6. Non-root USER postgres
    users = [arg.split(":", 1)[0].strip() for op, arg in final_stage if op == "USER"]
    if not users or users[-1] != "postgres":
        errors.append(f"Final stage must end with non-root USER postgres (got {users[-1] if users else 'none'!r})")

    # 7. ENTRYPOINT ["postgres"]
    entrypoints = [arg for op, arg in final_stage if op == "ENTRYPOINT"]
    if not entrypoints:
        errors.append('Final stage must set ENTRYPOINT ["postgres"]')
    else:
        parsed_ep = None
        try:
            parsed_ep = _parse_entrypoint(entrypoints[-1])
        except json.JSONDecodeError:
            errors.append(f"Invalid JSON ENTRYPOINT: {entrypoints[-1]!r}")
        if parsed_ep is not None and parsed_ep != ["postgres"]:
            errors.append(f'Final stage ENTRYPOINT must be ["postgres"] (got {parsed_ep!r})')

    return errors


def _pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _run(cmd: list[str], *, check: bool = True, timeout: int = 120) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, check=check, capture_output=True, text=True, timeout=timeout)


def _import_psycopg() -> tuple[str, Any]:
    try:
        import psycopg  # type: ignore[import-not-found]
        return "psycopg", psycopg
    except ImportError:
        pass
    try:
        import psycopg2  # type: ignore[import-not-found]
        return "psycopg2", psycopg2
    except ImportError:
        pass
    raise RuntimeError(
        "Neither `psycopg` nor `psycopg2` is installed. Install `psycopg[binary]` to run --live mode."
    )


def _wait_pg_isready(container: str, user: str, dbname: str, timeout_s: float = 60.0) -> float:
    start = time.monotonic()
    deadline = start + timeout_s
    last_err = ""
    while time.monotonic() < deadline:
        proc = _run(
            ["docker", "exec", container, "pg_isready", "-h", "127.0.0.1", "-p", "5432", "-U", user, "-d", dbname],
            check=False,
            timeout=10,
        )
        if proc.returncode == 0:
            return (time.monotonic() - start) * 1000.0
        last_err = (proc.stderr or proc.stdout).strip()
        time.sleep(0.15)
    logs = _run(["docker", "logs", container], check=False, timeout=15).stdout
    raise RuntimeError(f"pg_isready timed out after {timeout_s}s ({last_err})\nContainer logs:\n{logs}")


def _measure_rss_kib(container: str) -> int | None:
    proc = _run(
        ["docker", "exec", container, "sh", "-c", "awk '/^VmRSS:/ {print $2}' /proc/1/status"],
        check=False,
        timeout=10,
    )
    if proc.returncode == 0 and proc.stdout.strip().isdigit():
        return int(proc.stdout.strip())
    return None


def _measure_docker_mem(container: str) -> str | None:
    proc = _run(
        ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", container],
        check=False,
        timeout=15,
    )
    if proc.returncode == 0 and proc.stdout.strip():
        return proc.stdout.strip()
    return None


def run_live_e2e(
    *,
    dockerfile: Path,
    context: Path,
    image: str,
    skip_build: bool,
    keep_container: bool,
) -> dict[str, Any]:
    if shutil.which("docker") is None:
        raise RuntimeError("`docker` executable not found on PATH")
    driver_name, driver = _import_psycopg()

    suffix = uuid.uuid4().hex[:10]
    container = f"pgarbor-dropin-e2e-{suffix}"
    volume = f"pgarbor-dropin-vol-{suffix}"
    port = _pick_free_port()
    pg_user = "appuser"
    pg_db = "appdb"
    pg_password = f"pw-{secrets.token_hex(12)}"

    if not skip_build:
        subprocess.run(
            ["docker", "build", "-f", str(dockerfile), "-t", image, str(context)],
            check=True,
        )

    def connect():
        if driver_name == "psycopg":
            return driver.connect(
                host="127.0.0.1",
                port=port,
                user=pg_user,
                password=pg_password,
                dbname=pg_db,
                autocommit=True,
                connect_timeout=5,
            )
        conn = driver.connect(
            host="127.0.0.1",
            port=port,
            user=pg_user,
            password=pg_password,
            dbname=pg_db,
            connect_timeout=5,
        )
        conn.autocommit = True
        return conn

    with tempfile.TemporaryDirectory() as init_tmp:
        init_dir = Path(init_tmp)
        init_dir.chmod(0o755)
        init_sql = init_dir / "01-init.sql"
        init_sql.write_text(
            "CREATE TABLE e2e_items (id integer PRIMARY KEY, label text NOT NULL);\n"
            "INSERT INTO e2e_items (id, label) VALUES (1, 'from-initdb');\n",
            encoding="utf-8",
        )
        init_sql.chmod(0o644)

        _run(["docker", "volume", "create", volume])
        try:
            # First boot with POSTGRES_* env and /docker-entrypoint-initdb.d
            _run([
                "docker", "run", "-d",
                "--name", container,
                "-p", f"127.0.0.1:{port}:5432",
                "-e", f"POSTGRES_USER={pg_user}",
                "-e", f"POSTGRES_PASSWORD={pg_password}",
                "-e", f"POSTGRES_DB={pg_db}",
                "-v", f"{volume}:/var/lib/postgresql/data",
                "-v", f"{init_dir}:/docker-entrypoint-initdb.d:ro",
                image,
            ])
            cold_startup_ms = _wait_pg_isready(container, pg_user, pg_db)
            uid_out = _run(["docker", "exec", container, "id", "-u"]).stdout.strip()
            if uid_out == "0":
                raise AssertionError("Container is running as root (UID 0); expected non-root postgres user")

            with connect() as conn:
                with conn.cursor() as cur:
                    cur.execute("SELECT current_user, current_database()")
                    who = cur.fetchone()
                    assert who == (pg_user, pg_db), f"Unexpected session identity: {who!r}"
                    cur.execute("SELECT id, label FROM e2e_items ORDER BY id")
                    assert cur.fetchall() == [(1, "from-initdb")], "initdb seed row missing"
                    cur.execute("INSERT INTO e2e_items (id, label) VALUES (2, 'after-boot')")

            rss_kib = _measure_rss_kib(container)
            mem_usage = _measure_docker_mem(container)

            # Restart against the same PGDATA volume without re-providing POSTGRES_PASSWORD
            _run(["docker", "stop", container], timeout=30)
            _run(["docker", "rm", container], timeout=30)

            _run([
                "docker", "run", "-d",
                "--name", container,
                "-p", f"127.0.0.1:{port}:5432",
                "-v", f"{volume}:/var/lib/postgresql/data",
                image,
            ])
            restart_startup_ms = _wait_pg_isready(container, pg_user, pg_db)

            with connect() as conn:
                with conn.cursor() as cur:
                    cur.execute("SELECT id, label FROM e2e_items ORDER BY id")
                    rows = cur.fetchall()
                    assert rows == [(1, "from-initdb"), (2, "after-boot")], f"Persistence failed: {rows!r}"

            return {
                "ok": True,
                "image": image,
                "driver": driver_name,
                "uid": int(uid_out) if uid_out.isdigit() else uid_out,
                "cold_startup_ms": round(cold_startup_ms, 1),
                "restart_startup_ms": round(restart_startup_ms, 1),
                "rss_kib": rss_kib,
                "rss_mib": round(rss_kib / 1024.0, 2) if rss_kib is not None else None,
                "docker_mem_usage": mem_usage,
                "postgres_init_verified": True,
                "initdb_d_verified": True,
                "pg_isready_verified": True,
                "persistence_verified": True,
            }
        finally:
            if not keep_container:
                _run(["docker", "rm", "-f", container], check=False, timeout=30)
                _run(["docker", "volume", "rm", volume], check=False, timeout=30)


def _self_test() -> None:
    good = """\
# Supports POSTGRES_USER, POSTGRES_PASSWORD, POSTGRES_DB
FROM rust:1.97-slim-bookworm AS builder
USER root
RUN echo build

FROM debian:bookworm-slim AS runtime
ENV PGDATA=/var/lib/postgresql/data \\
    POSTGRES_USER=postgres \\
    POSTGRES_DB=postgres
RUN mkdir -p /docker-entrypoint-initdb.d
EXPOSE 5432
HEALTHCHECK CMD pg_isready || exit 1
USER postgres
ENTRYPOINT ["postgres"]
"""
    assert check_dockerfile_text(good) == [], f"Unexpected errors: {check_dockerfile_text(good)}"

    # Missing each requirement individually must fail
    mutations = [
        ("EXPOSE 5432", "EXPOSE 9999", "EXPOSE 5432"),
        ("PGDATA=/var/lib/postgresql/data", "FOO=bar", "PGDATA"),
        ("POSTGRES_PASSWORD", "OTHER_SECRET", "POSTGRES_PASSWORD"),
        ("/docker-entrypoint-initdb.d", "/opt/init", "/docker-entrypoint-initdb.d"),
        ("HEALTHCHECK CMD pg_isready || exit 1", "HEALTHCHECK NONE", "HEALTHCHECK"),
        ("USER postgres", "USER root", "USER postgres"),
        ('ENTRYPOINT ["postgres"]', 'ENTRYPOINT ["pgarbor", "serve"]', 'ENTRYPOINT'),
    ]
    for needle, replacement, expected in mutations:
        broken = good.replace(needle, replacement)
        errs = check_dockerfile_text(broken)
        assert any(expected in err for err in errs), f"Expected error mentioning {expected!r} for {needle!r}, got {errs!r}"

    # Verify the actual repository Dockerfile.postgres-dropin passes
    repo_errs = check_dockerfile(DEFAULT_DOCKERFILE)
    assert repo_errs == [], f"Dockerfile.postgres-dropin failed checks: {repo_errs}"

    print("docker_dropin_e2e.py self-test PASSED")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dockerfile", type=Path, default=DEFAULT_DOCKERFILE, help="Path to Dockerfile.postgres-dropin")
    parser.add_argument("--context", type=Path, default=REPO_ROOT, help="Docker build context directory")
    parser.add_argument("--image", default="pgarbor-postgres-dropin:e2e", help="Image tag for --live mode")
    parser.add_argument("--self-test", action="store_true", help="Run hermetic validator unit tests")
    parser.add_argument("--dockerfile-check", action="store_true", help="Validate Dockerfile.postgres-dropin statically")
    parser.add_argument("--live", action="store_true", help="Build/run live Docker drop-in E2E verification")
    parser.add_argument("--skip-build", action="store_true", help="Reuse existing --image tag in --live mode")
    parser.add_argument("--keep-container", action="store_true", help="Keep container and volume after --live mode")
    args = parser.parse_args()

    if not (args.self_test or args.dockerfile_check or args.live):
        parser.error("Specify at least one of --self-test, --dockerfile-check, or --live")

    if args.self_test:
        _self_test()

    if args.dockerfile_check:
        errors = check_dockerfile(args.dockerfile)
        if errors:
            for err in errors:
                print(f"ERROR: {err}", file=sys.stderr)
            return 1
        print(f"Dockerfile check PASSED: {args.dockerfile}")

    if args.live:
        report = run_live_e2e(
            dockerfile=args.dockerfile,
            context=args.context,
            image=args.image,
            skip_build=args.skip_build,
            keep_container=args.keep_container,
        )
        print(json.dumps(report, indent=2, sort_keys=True))

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
