#!/usr/bin/env python3
"""Live end-to-end driver & drop-in compatibility matrix for PGArbor (issue #189 / #235).

Exercises a running PGArbor server (TLS-enabled) using `psycopg` (v3) and `pg_dump`/`psql`:
  - sslmode=require, verify-ca, verify-full (and pg_stat_ssl verification)
  - server-side named cursors
  - COPY IN and COPY OUT
  - extended protocol & prepared statements
  - savepoints & rollback to savepoint
  - LISTEN / NOTIFY across two connections
  - advisory locks (pg_try_advisory_lock / pg_advisory_unlock)
  - bidirectional pg_dump -> psql roundtrip (PGArbor <-> PGArbor, or PGArbor <-> PG 18.7 when
    --oracle-dsn is supplied)

Example:
  python3 tests/apps/driver_matrix.py \\
    --host 127.0.0.1 --port 5432 --user postgres --dbname postgres \\
    --sslrootcert /path/to/ca.crt [--password secret] [--oracle-dsn postgresql://...]
"""

from __future__ import annotations

import argparse
import io
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

try:
    import psycopg
except ImportError as exc:  # pragma: no cover
    print(f"error: psycopg (v3) is required: {exc}", file=sys.stderr)
    sys.exit(2)


def make_conninfo(args: argparse.Namespace, sslmode: str, *, include_rootcert: bool = True) -> dict[str, object]:
    kw: dict[str, object] = {
        "host": args.host,
        "port": args.port,
        "user": args.user,
        "dbname": args.dbname,
        "sslmode": sslmode,
        "connect_timeout": 10,
    }
    if args.password is not None:
        kw["password"] = args.password
    if include_rootcert and args.sslrootcert:
        kw["sslrootcert"] = str(args.sslrootcert)
    if args.sslcert and args.sslkey:
        kw["sslcert"] = str(args.sslcert)
        kw["sslkey"] = str(args.sslkey)
    return kw


def check_ssl_modes(args: argparse.Namespace) -> None:
    modes = ["require"]
    if args.sslrootcert:
        modes.extend(["verify-ca", "verify-full"])
    for mode in modes:
        with psycopg.connect(**make_conninfo(args, mode, include_rootcert=(mode != "require"))) as conn:
            with conn.cursor() as cur:
                cur.execute(
                    "SELECT ssl, version, cipher, bits, client_dn, issuer_dn "
                    "FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
                )
                row = cur.fetchone()
                assert row is not None, f"missing pg_stat_ssl row for sslmode={mode}"
                ssl_on, version, cipher, bits, client_dn, issuer_dn = row
                assert ssl_on is True, f"expected ssl=true for sslmode={mode}, got {row!r}"
                assert version in ("TLSv1.2", "TLSv1.3"), f"unexpected TLS version {version!r}"
                assert cipher, f"empty cipher for sslmode={mode}"
                assert bits and bits >= 128, f"unexpected cipher bits {bits!r}"
                if args.sslcert and args.sslkey:
                    assert client_dn, f"expected client_dn when client cert supplied, got {row!r}"
                    assert issuer_dn, f"expected issuer_dn when client cert supplied, got {row!r}"
        print(f"PASS sslmode={mode} ({version}, {cipher}, {bits} bits)")


def check_extended_and_prepared(conn: psycopg.Connection) -> None:
    with conn.cursor() as cur:
        cur.execute("DROP TABLE IF EXISTS dm_items")
        cur.execute("CREATE TABLE dm_items (id integer PRIMARY KEY, label text NOT NULL, amt numeric(10,2))")
        for i in range(1, 21):
            cur.execute(
                "INSERT INTO dm_items (id, label, amt) VALUES (%s, %s, %s)",
                (i, f"item-{i}", f"{i}.50"),
                prepare=True,
            )
        cur.execute("SELECT id, label, amt FROM dm_items WHERE id = %s", (7,), prepare=True)
        row = cur.fetchone()
        assert row is not None and row[0] == 7 and row[1] == "item-7", f"unexpected row {row!r}"
        cur.execute("SELECT count(*) FROM dm_items WHERE id > %s", (10,), prepare=True)
        assert cur.fetchone() == (10,)
    conn.commit()
    print("PASS extended protocol & prepared statements")


def check_server_side_cursor(conn: psycopg.Connection) -> None:
    seen: list[int] = []
    with conn.cursor(name="dm_cursor") as cur:
        cur.execute("SELECT id FROM dm_items ORDER BY id")
        while True:
            batch = cur.fetchmany(6)
            if not batch:
                break
            seen.extend(r[0] for r in batch)
    conn.commit()
    assert seen == list(range(1, 21)), f"cursor returned {seen!r}"
    print("PASS server-side cursor")


def check_copy_in_out(conn: psycopg.Connection) -> None:
    with conn.cursor() as cur:
        cur.execute("DROP TABLE IF EXISTS dm_copy")
        cur.execute("CREATE TABLE dm_copy (id integer, name text)")
        with cur.copy("COPY dm_copy (id, name) FROM STDIN WITH (FORMAT csv)") as copy:
            for i in range(1, 101):
                copy.write(f"{i},row-{i}\n".encode("utf-8"))
        buf = io.BytesIO()
        with cur.copy("COPY (SELECT id, name FROM dm_copy ORDER BY id) TO STDOUT WITH (FORMAT csv)") as copy:
            for chunk in copy:
                buf.write(chunk)
        lines = buf.getvalue().decode("utf-8").strip().splitlines()
        assert len(lines) == 100, f"expected 100 CSV lines, got {len(lines)}"
        assert lines[0] == "1,row-1" and lines[-1] == "100,row-100", (lines[0], lines[-1])
    conn.commit()
    print("PASS COPY IN/OUT")


def check_savepoints(conn: psycopg.Connection) -> None:
    with conn.cursor() as cur:
        cur.execute("DELETE FROM dm_items WHERE id > 20")
        cur.execute("INSERT INTO dm_items (id, label, amt) VALUES (21, 'keep', 1.00)")
        with conn.transaction():
            cur.execute("INSERT INTO dm_items (id, label, amt) VALUES (22, 'discard', 2.00)")
            try:
                with conn.transaction():
                    cur.execute("INSERT INTO dm_items (id, label, amt) VALUES (23, 'inner-discard', 3.00)")
                    raise RuntimeError("trigger savepoint rollback")
            except RuntimeError:
                pass
            cur.execute("SELECT count(*) FROM dm_items WHERE id = 23")
            assert cur.fetchone() == (0,)
        cur.execute("SELECT count(*) FROM dm_items WHERE id IN (21, 22)")
        assert cur.fetchone() == (2,)
        cur.execute("DELETE FROM dm_items WHERE id >= 21")
    conn.commit()
    print("PASS savepoints")


def check_listen_notify(args: argparse.Namespace) -> None:
    received: list[tuple[str, str]] = []
    ready = threading.Event()
    sslmode = "verify-full" if args.sslrootcert else "require"
    kw = make_conninfo(args, sslmode, include_rootcert=bool(args.sslrootcert))

    def listener() -> None:
        with psycopg.connect(**kw, autocommit=True) as lconn:
            lconn.execute("LISTEN dm_chan")
            ready.set()
            for notify in lconn.notifies(timeout=5.0, stop_after=1):
                received.append((notify.channel, notify.payload))

    t = threading.Thread(target=listener, daemon=True)
    t.start()
    assert ready.wait(timeout=5.0), "listener did not become ready"
    time.sleep(0.1)
    with psycopg.connect(**kw, autocommit=True) as sconn:
        sconn.execute("NOTIFY dm_chan, 'hello-tls'")
    t.join(timeout=6.0)
    assert received == [("dm_chan", "hello-tls")], f"unexpected notifications: {received!r}"
    print("PASS LISTEN/NOTIFY")


def check_advisory_locks(args: argparse.Namespace) -> None:
    sslmode = "verify-full" if args.sslrootcert else "require"
    kw = make_conninfo(args, sslmode, include_rootcert=bool(args.sslrootcert))
    key = 987654321
    with psycopg.connect(**kw, autocommit=True) as c1, psycopg.connect(**kw, autocommit=True) as c2:
        assert c1.execute("SELECT pg_try_advisory_lock(%s)", (key,)).fetchone() == (True,)
        assert c2.execute("SELECT pg_try_advisory_lock(%s)", (key,)).fetchone() == (False,)
        assert c1.execute("SELECT pg_advisory_unlock(%s)", (key,)).fetchone() == (True,)
        assert c2.execute("SELECT pg_try_advisory_lock(%s)", (key,)).fetchone() == (True,)
        assert c2.execute("SELECT pg_advisory_unlock(%s)", (key,)).fetchone() == (True,)
    print("PASS advisory locks")


def _resolve_pg_tool(tool: str, docker_container: str | None) -> tuple[list[str], bool]:
    local = shutil.which(tool)
    if local:
        return [local], False
    if docker_container and shutil.which("docker"):
        return ["docker", "exec", "-i", docker_container, tool], True
    return [], False


def _docker_rewrite_host(dsn: str) -> str:
    return dsn.replace("@127.0.0.1:", "@host.docker.internal:").replace("@localhost:", "@host.docker.internal:")


def check_pg_dump_roundtrip(args: argparse.Namespace) -> None:
    pg_dump_base, dump_docker = _resolve_pg_tool("pg_dump", args.docker_pg_container)
    psql_base, psql_docker = _resolve_pg_tool("psql", args.docker_pg_container)
    if not pg_dump_base or not psql_base:
        print("SKIP pg_dump roundtrip (pg_dump/psql not found in PATH)")
        return

    def run_pg_cmd(base: list[str], via_docker: bool, cmd_args: list[str], env_extra: dict[str, str], stdin_bytes: bytes | None = None) -> bytes:
        cmd = list(base)
        if via_docker:
            docker_prefix = base[:-1]
            bin_name = base[-1]
            env_flags: list[str] = []
            for k, v in env_extra.items():
                env_flags.extend(["-e", f"{k}={v}"])
            cmd = [*docker_prefix[:2], *env_flags, *docker_prefix[2:], bin_name]
        cmd.extend(cmd_args)
        env = {**__import__("os").environ, **env_extra} if not via_docker else __import__("os").environ.copy()
        proc = subprocess.run(cmd, input=stdin_bytes, capture_output=True, env=env)
        if proc.returncode != 0:
            raise RuntimeError(
                f"{base[-1]} failed (rc={proc.returncode}): {proc.stderr.decode('utf-8', 'replace')}"
            )
        return proc.stdout

    env = {"PGPASSWORD": args.password} if args.password is not None else {}
    if args.sslrootcert:
        if not dump_docker and not psql_docker:
            env["PGSSLROOTCERT"] = str(args.sslrootcert)
            env["PGSSLMODE"] = "verify-full"
        else:
            env["PGSSLMODE"] = "require"
    else:
        env["PGSSLMODE"] = "require"

    src_dsn = f"postgresql://{args.user}@{args.host}:{args.port}/{args.dbname}"
    src_cmd_dsn = _docker_rewrite_host(src_dsn) if dump_docker else src_dsn
    with tempfile.TemporaryDirectory() as tmpdir:
        dump_bytes = run_pg_cmd(
            pg_dump_base,
            dump_docker,
            ["--no-owner", "--no-privileges", "-t", "dm_items", "-t", "dm_copy", src_cmd_dsn],
            env,
        )
        assert len(dump_bytes) > 0, "pg_dump produced empty dump"
        _ = tmpdir

        target_dsn = args.oracle_dsn or src_dsn
        target_cmd_dsn = _docker_rewrite_host(target_dsn) if psql_docker else target_dsn
        target_env = {} if args.oracle_dsn else env
        with psycopg.connect(args.oracle_dsn) if args.oracle_dsn else psycopg.connect(
            **make_conninfo(args, "verify-full" if args.sslrootcert else "require", include_rootcert=bool(args.sslrootcert))
        ) as tconn:
            with tconn.cursor() as cur:
                cur.execute("DROP TABLE IF EXISTS dm_items")
                cur.execute("DROP TABLE IF EXISTS dm_copy")
            tconn.commit()
        run_pg_cmd(psql_base, psql_docker, ["-v", "ON_ERROR_STOP=1", target_cmd_dsn], target_env, stdin_bytes=dump_bytes)
        if args.oracle_dsn:
            oracle_cmd_dsn = _docker_rewrite_host(args.oracle_dsn) if dump_docker else args.oracle_dsn
            oracle_dump = run_pg_cmd(
                pg_dump_base,
                dump_docker,
                ["--no-owner", "--no-privileges", "-t", "dm_items", "-t", "dm_copy", oracle_cmd_dsn],
                {},
            )
            with psycopg.connect(
                **make_conninfo(args, "verify-full" if args.sslrootcert else "require", include_rootcert=bool(args.sslrootcert))
            ) as sconn:
                with sconn.cursor() as cur:
                    cur.execute("DROP TABLE IF EXISTS dm_items")
                    cur.execute("DROP TABLE IF EXISTS dm_copy")
                sconn.commit()
            src_restore_dsn = _docker_rewrite_host(src_dsn) if psql_docker else src_dsn
            run_pg_cmd(psql_base, psql_docker, ["-v", "ON_ERROR_STOP=1", src_restore_dsn], env, stdin_bytes=oracle_dump)
            print("PASS bidirectional pg_dump roundtrip (PGArbor <-> oracle)")
        else:
            print("PASS pg_dump roundtrip (PGArbor -> PGArbor)")


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Live driver and TLS compatibility matrix for PGArbor")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=5432)
    p.add_argument("--user", default="postgres")
    p.add_argument("--password", default=None)
    p.add_argument("--dbname", default="postgres")
    p.add_argument("--sslrootcert", type=Path, default=None)
    p.add_argument("--sslcert", type=Path, default=None)
    p.add_argument("--sslkey", type=Path, default=None)
    p.add_argument("--oracle-dsn", default=None, help="Optional PG 18.7 DSN for bidirectional pg_dump roundtrip")
    p.add_argument(
        "--docker-pg-container",
        default=None,
        help="Optional Docker container to invoke pg_dump/psql from when not installed locally",
    )
    return p.parse_args()


def main() -> int:
    args = parse_args()
    check_ssl_modes(args)
    sslmode = "verify-full" if args.sslrootcert else "require"
    with psycopg.connect(**make_conninfo(args, sslmode, include_rootcert=bool(args.sslrootcert))) as conn:
        check_extended_and_prepared(conn)
        check_server_side_cursor(conn)
        check_copy_in_out(conn)
        check_savepoints(conn)
    check_listen_notify(args)
    check_advisory_locks(args)
    check_pg_dump_roundtrip(args)
    print("ALL MATRIX CHECKS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
