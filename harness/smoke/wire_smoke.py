"""Wire smoke test: start `pgarbor serve` on a fresh .pga, drive it with psycopg (real PG driver)."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import IO, Optional, Sequence

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_BIN = os.path.join(ROOT, "target", "debug", "pgarbor")
LISTENING_RE = re.compile(r"^pgarbor: listening on 127\.0\.0\.1:(\d+)\s*$")

QUERIES: list[str] = [
    "SELECT 1",
    "SELECT version()",
    "SHOW server_version",
    "CREATE TABLE t(a int primary key, b text, c numeric, d timestamptz default now())",
    "INSERT INTO t(a,b,c) VALUES (1,'x',1.5),(2,'y',NULL)",
    "SELECT a,b,c FROM t ORDER BY a",
    "UPDATE t SET b = b || '!' WHERE a = 1",
    "SELECT count(*), sum(c) FROM t",
    "DELETE FROM t WHERE a = 2",
    "SELECT current_schema(), current_user",
    "SELECT table_name FROM information_schema.tables WHERE table_schema='public'",
    "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.relname='t'",
    "BEGIN",
    "INSERT INTO t(a,b) VALUES (3,'z')",
    "ROLLBACK",
    "SELECT count(*) FROM t",
]

EXPECTED_ERRORS: list[tuple[str, str]] = [
    ("INSERT INTO t(a) VALUES (1)", "23505"),
]


def parse_listening_port(line: str) -> Optional[int]:
    """Parse ``pgarbor: listening on 127.0.0.1:<port>``; return the port or None."""
    m = LISTENING_RE.match(line.rstrip("\r\n"))
    if not m:
        return None
    port = int(m.group(1))
    return port if 1 <= port <= 65535 else None


def wait_for_listening_port(
    stream: IO[str],
    log_lines: list[str],
    timeout_s: float = 10.0,
) -> tuple[Optional[int], threading.Thread]:
    """Drain ``stream`` on a background thread and wait for the listening announcement."""
    ready = threading.Event()
    eof = threading.Event()
    found: dict[str, Optional[int]] = {"port": None}

    def _reader() -> None:
        try:
            for line in stream:
                log_lines.append(line)
                if found["port"] is None:
                    port = parse_listening_port(line)
                    if port is not None:
                        found["port"] = port
                        ready.set()
        finally:
            eof.set()

    thread = threading.Thread(target=_reader, daemon=True)
    thread.start()
    deadline = time.monotonic() + timeout_s
    while not ready.is_set() and not eof.is_set():
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        ready.wait(timeout=min(0.05, remaining))
    return found["port"], thread


def run_smoke(
    bin_path: str,
    requested_port: int = 0,
    ready_timeout_s: float = 10.0,
) -> int:
    import psycopg

    d = tempfile.mkdtemp(prefix="pgarbor-wire-")
    db = os.path.join(d, "w.pga")
    srv: Optional[subprocess.Popen[str]] = None
    reader: Optional[threading.Thread] = None
    log_lines: list[str] = []
    ok = fail = 0
    try:
        subprocess.run([bin_path, "init", db], check=True, capture_output=True)
        srv = subprocess.Popen(
            [
                bin_path,
                "serve",
                db,
                "--host",
                "127.0.0.1",
                "--port",
                str(requested_port),
                "--auth",
                "trust",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )
        assert srv.stdout is not None
        port, reader = wait_for_listening_port(srv.stdout, log_lines, timeout_s=ready_timeout_s)
        if port is None:
            print("ERR  pgarbor serve did not announce a listening port on 127.0.0.1")
            fail += 1
        else:
            with psycopg.connect(
                f"postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable",
                autocommit=True,
                connect_timeout=5,
            ) as c:
                print(
                    f"connected on 127.0.0.1:{port}; server_version",
                    c.info.parameter_status("server_version"),
                )
                for q in QUERIES:
                    try:
                        cur = c.execute(q)
                        rows = cur.fetchall() if cur.description else ""
                        print(f"OK   {q} -> {cur.statusmessage} {rows}")
                        ok += 1
                    except Exception as e:
                        print(f"ERR  {q} -> {type(e).__name__}: {str(e).splitlines()[0]}")
                        fail += 1

                for q, want_sqlstate in EXPECTED_ERRORS:
                    try:
                        c.execute(q)
                        print(f"ERR  expected {want_sqlstate} for {q}, but statement succeeded")
                        fail += 1
                    except psycopg.Error as e:
                        if e.sqlstate == want_sqlstate:
                            print(
                                f"OK   expected error {want_sqlstate} for {q} -> "
                                f"{str(e).splitlines()[0]}"
                            )
                            ok += 1
                        else:
                            print(
                                f"ERR  expected {want_sqlstate} for {q}, got {e.sqlstate!r}: "
                                f"{str(e).splitlines()[0]}"
                            )
                            fail += 1
                    except Exception as e:
                        print(f"ERR  expected {want_sqlstate} for {q}, got {type(e).__name__}: {e}")
                        fail += 1

                def check(name: str, got: object, want: object) -> None:
                    nonlocal ok, fail
                    if got == want:
                        print(f"OK   check {name} -> {got!r}")
                        ok += 1
                    else:
                        print(f"ERR  check {name} -> got {got!r}, want {want!r}")
                        fail += 1

                try:
                    n = lambda: c.execute("SELECT count(*) FROM t").fetchone()[0]  # noqa: E731
                    check(
                        "UPDATE changed value",
                        c.execute("SELECT b FROM t WHERE a = 1").fetchone()[0],
                        "x!",
                    )
                    check(
                        "information_schema filter",
                        [
                            r[0]
                            for r in c.execute(
                                "SELECT table_name FROM information_schema.tables "
                                "WHERE table_schema='public'"
                            )
                        ],
                        ["t"],
                    )
                    before = n()
                    c.execute("BEGIN")
                    c.execute("INSERT INTO t(a,b) VALUES (100,'tmp')")
                    check("count inside txn", n(), before + 1)
                    c.execute("ROLLBACK")
                    check("ROLLBACK restores count", n(), before)
                except Exception as e:
                    print("ERR  checks ->", type(e).__name__, str(e).splitlines()[0])
                    fail += 1

                try:
                    cur = c.execute("SELECT a, b FROM t WHERE a = %s", (1,))
                    check("extended/params", cur.fetchall(), [(1, "x!")])
                except Exception as e:
                    print("ERR  extended/params ->", type(e).__name__, str(e).splitlines()[0])
                    fail += 1
    except Exception as e:
        print("CONNECT FAIL", type(e).__name__, e)
        fail += 1
    finally:
        if srv is not None:
            if srv.poll() is None:
                srv.terminate()
            try:
                rc = srv.wait(timeout=5)
                if rc != 0:
                    print(f"ERR  pgarbor serve exited with status {rc} on SIGTERM")
                    fail += 1
            except subprocess.TimeoutExpired:
                srv.kill()
                srv.wait()
                print("ERR  pgarbor serve did not exit within 5s of SIGTERM")
                fail += 1
        if reader is not None:
            reader.join(timeout=2)
        if srv is not None and srv.stdout is not None:
            srv.stdout.close()
        if fail and log_lines:
            print("--- server log ---\n" + "".join(log_lines)[-2000:])
        shutil.rmtree(d, ignore_errors=True)
    print(f"summary: {ok} ok, {fail} err")
    return 1 if fail else 0


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    requested_port = int(args[0]) if args else 0
    bin_path = os.environ.get("PGARBOR_BIN") or DEFAULT_BIN
    return run_smoke(bin_path=bin_path, requested_port=requested_port)


if __name__ == "__main__":
    sys.exit(main())
