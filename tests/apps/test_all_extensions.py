#!/usr/bin/env python3
"""Smoke test: CREATE EXTENSION + DROP EXTENSION for every row in pg_available_extensions.

Starts a temporary `pgarbor serve` instance over TCP, queries `pg_available_extensions`,
and executes `CREATE EXTENSION "<name>" CASCADE` followed by `DROP EXTENSION "<name>" CASCADE`
for each available extension. Reports exact pass/fail counts with no hardcoded allowlist.

Zero external dependencies (uses a minimal stdlib PostgreSQL v3 simple-query wire client).
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any


def encode_startup(user: str = "postgres", database: str = "postgres") -> bytes:
    params = f"user\x00{user}\x00database\x00{database}\x00\x00".encode("utf-8")
    # Protocol version 3.0 = 196608
    length = 4 + 4 + len(params)
    return struct.pack("!II", length, 196608) + params


def encode_query(sql: str) -> bytes:
    payload = sql.encode("utf-8") + b"\x00"
    return b"Q" + struct.pack("!I", 4 + len(payload)) + payload


def encode_terminate() -> bytes:
    return b"X" + struct.pack("!I", 4)


def parse_error_fields(payload: bytes) -> dict[str, str]:
    fields: dict[str, str] = {}
    i = 0
    while i < len(payload) and payload[i] != 0:
        code = chr(payload[i])
        end = payload.find(b"\x00", i + 1)
        if end == -1:
            break
        fields[code] = payload[i + 1:end].decode("utf-8", errors="replace")
        i = end + 1
    return fields


def parse_data_row(payload: bytes) -> list[str | None]:
    ncols = struct.unpack("!H", payload[:2])[0]
    offset = 2
    row: list[str | None] = []
    for _ in range(ncols):
        flen = struct.unpack("!i", payload[offset:offset + 4])[0]
        offset += 4
        if flen < 0:
            row.append(None)
        else:
            row.append(payload[offset:offset + flen].decode("utf-8", errors="replace"))
            offset += flen
    return row


class PgWireClient:
    """Minimal stdlib PostgreSQL v3 simple-query TCP client."""

    def __init__(self, host: str, port: int, timeout: float = 15.0) -> None:
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        self._startup()

    def _recv_exact(self, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise ConnectionError("unexpected EOF from PGArbor server")
            buf.extend(chunk)
        return bytes(buf)

    def _recv_msg(self) -> tuple[str, bytes]:
        header = self._recv_exact(5)
        tag = chr(header[0])
        length = struct.unpack("!I", header[1:5])[0]
        payload = self._recv_exact(length - 4) if length > 4 else b""
        return tag, payload

    def _startup(self) -> None:
        self.sock.sendall(encode_startup())
        while True:
            tag, payload = self._recv_msg()
            if tag == "R":
                auth_code = struct.unpack("!I", payload[:4])[0]
                if auth_code != 0:
                    raise RuntimeError(f"unsupported auth method in smoke test: {auth_code}")
            elif tag == "E":
                err = parse_error_fields(payload)
                raise RuntimeError(f"startup failed [{err.get('C', '?')}]: {err.get('M', '')}")
            elif tag == "Z":
                return

    def query(self, sql: str) -> tuple[bool, list[list[str | None]], str | None, str | None]:
        """Run a simple query. Returns (ok, rows, sqlstate, error_message)."""
        self.sock.sendall(encode_query(sql))
        rows: list[list[str | None]] = []
        sqlstate: str | None = None
        message: str | None = None
        while True:
            tag, payload = self._recv_msg()
            if tag == "D":
                rows.append(parse_data_row(payload))
            elif tag == "E":
                err = parse_error_fields(payload)
                sqlstate = err.get("C", "?????")
                message = err.get("M", "")
            elif tag == "Z":
                return (sqlstate is None), rows, sqlstate, message

    def close(self) -> None:
        try:
            self.sock.sendall(encode_terminate())
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def quote_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def find_pgarbor_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    found = shutil.which("pgarbor")
    if found:
        return found
    for candidate in ("target/debug/pgarbor", "target/release/pgarbor"):
        if Path(candidate).is_file():
            return str(Path(candidate).resolve())
    raise FileNotFoundError("pgarbor binary not found; pass --pgarbor-bin")


def _extract_port(line: str) -> int | None:
    m = re.search(r'127\.0\.0\.1:(\d+)', line)
    if m:
        return int(m.group(1))
    m = re.search(r'\bport[=:\s]+(\d+)\b', line, re.I)
    if m:
        return int(m.group(1))
    return None


def start_server(pgarbor_bin: str, db_path: Path, timeout: float = 15.0) -> tuple[subprocess.Popen[str], int, list[str]]:
    proc = subprocess.Popen(
        [
            pgarbor_bin, "serve",
            "--db", str(db_path),
            "--host", "127.0.0.1",
            "--port", "0",
            "--auth", "trust",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    port_box: list[int] = []
    logs: list[str] = []
    lock = threading.Lock()
    ready = threading.Event()

    def drain(stream: Any) -> None:
        if stream is None:
            return
        for line in stream:
            with lock:
                logs.append(line.rstrip("\n"))
                if not port_box:
                    p = _extract_port(line)
                    if p:
                        port_box.append(p)
                        ready.set()

    t_out = threading.Thread(target=drain, args=(proc.stdout,), daemon=True)
    t_err = threading.Thread(target=drain, args=(proc.stderr,), daemon=True)
    t_out.start()
    t_err.start()

    deadline = time.monotonic() + timeout
    while not ready.is_set() and time.monotonic() < deadline:
        if proc.poll() is not None:
            break
        ready.wait(timeout=0.1)

    if not port_box:
        proc.terminate()
        raise RuntimeError(f"failed to detect listening port from pgarbor serve:\n" + "\n".join(logs[-20:]))
    return proc, port_box[0], logs


def run_suite(pgarbor_bin: str) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="pgarbor-all-ext-") as td:
        db_path = Path(td) / "ext_smoke.pga"
        subprocess.run([pgarbor_bin, "init", str(db_path)], check=True, capture_output=True, text=True)
        proc, port, _logs = start_server(pgarbor_bin, db_path)
        client: PgWireClient | None = None
        results: list[dict[str, Any]] = []
        try:
            client = PgWireClient("127.0.0.1", port, timeout=15.0)
            ok, rows, code, msg = client.query(
                "SELECT name, default_version, installed_version FROM pg_available_extensions ORDER BY name"
            )
            if not ok:
                raise RuntimeError(f"failed to query pg_available_extensions [{code}]: {msg}")

            extensions = [(r[0] or "", r[1] or "", r[2]) for r in rows]
            for name, version, installed_version in extensions:
                qname = quote_ident(name)
                entry: dict[str, Any] = {
                    "name": name,
                    "version": version,
                    "installed_version": installed_version,
                    "ok": False,
                    "phase": "",
                    "sqlstate": None,
                    "error": None,
                }
                if installed_version is not None:
                    entry["ok"] = True
                    entry["phase"] = "pre-installed"
                    results.append(entry)
                    continue
                ok_c, _, code_c, msg_c = client.query(f"CREATE EXTENSION {qname} CASCADE")
                if not ok_c:
                    entry["phase"] = "create"
                    entry["sqlstate"] = code_c
                    entry["error"] = msg_c
                    results.append(entry)
                    continue
                ok_d, _, code_d, msg_d = client.query(f"DROP EXTENSION {qname} CASCADE")
                if not ok_d:
                    entry["phase"] = "drop"
                    entry["sqlstate"] = code_d
                    entry["error"] = msg_d
                    results.append(entry)
                    continue
                entry["ok"] = True
                entry["phase"] = "create+drop"
                results.append(entry)
        finally:
            if client is not None:
                client.close()
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)

    passed = sum(1 for r in results if r["ok"])
    pre_installed = [r["name"] for r in results if r["phase"] == "pre-installed"]
    failed = [r for r in results if not r["ok"]]
    return {
        "total": len(results),
        "passed": passed,
        "pre_installed": pre_installed,
        "failed_count": len(failed),
        "failed": failed,
        "results": results,
    }


def _self_test() -> int:
    msg = encode_startup("alice", "mydb")
    assert struct.unpack("!I", msg[:4])[0] == len(msg)
    assert struct.unpack("!I", msg[4:8])[0] == 196608
    assert b"user\x00alice\x00database\x00mydb\x00\x00" in msg

    q = encode_query("SELECT 1")
    assert q[0:1] == b"Q"
    assert struct.unpack("!I", q[1:5])[0] == len(q) - 1

    err_payload = b"SERROR\x00C42704\x00Maccess method \"bloom\" does not exist\x00\x00"
    err = parse_error_fields(err_payload)
    assert err["C"] == "42704" and "bloom" in err["M"]

    # Two columns: "bloom" and NULL.
    row_payload = struct.pack("!Hi", 2, 5) + b"bloom" + struct.pack("!i", -1)
    assert parse_data_row(row_payload) == ["bloom", None]

    assert quote_ident('foo"bar') == '"foo""bar"'
    assert _extract_port("listening on 127.0.0.1:54399") == 54399
    assert _extract_port("postgres://127.0.0.1:12345/postgres") == 12345

    print("test_all_extensions self-test: all checks passed.")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pgarbor-bin", help="Path to pgarbor binary (defaults to PATH or target/{debug,release}/pgarbor)")
    parser.add_argument("--json", action="store_true", help="Emit JSON report on stdout")
    parser.add_argument("--self-test", action="store_true", help="Run offline protocol/parser self-tests and exit")
    args = parser.parse_args(argv)

    if args.self_test:
        return _self_test()

    pgarbor_bin = find_pgarbor_bin(args.pgarbor_bin)
    report = run_suite(pgarbor_bin)
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(f"Extensions tested: {report['total']} ({report['passed']} passed, {report['failed_count']} failed)")
        for r in report["results"]:
            if r["phase"] == "pre-installed":
                print(f"  PASS {r['name']} ({r['installed_version']}) (pre-installed)")
        for f in report["failed"]:
            print(f"  FAIL {f['name']} ({f['version']}) [{f['phase']}] {f['sqlstate']}: {f['error']}")
    return 0 if report["failed_count"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
