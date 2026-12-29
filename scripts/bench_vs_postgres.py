#!/usr/bin/env python3
"""Zero-dependency PGArbor vs PostgreSQL benchmark CLI.

Compares a target `pgarbor` binary (or `--pgarbor-dsn`) against a target
PostgreSQL instance (`--pg-dsn`) across:
  - cold_start_ms            (pgarbor init + serve until SELECT 1)
  - simple_select_qps        (simple SELECT 1 throughput)
  - indexed_lookup_qps       (PK-indexed point lookups via extended protocol)
  - bulk_insert_rows_per_sec (multi-value bulk INSERT throughput)
  - oltp_tps                 (TPC-B-like read/write TPS; pgbench or wire client)

Every report prominently queries and prints live durability settings
(`fsync`, `synchronous_commit`, `full_page_writes`) for BOTH servers alongside
every result row so comparisons remain transparent and apples-to-apples.

Stdlib-only Python 3.
"""
from __future__ import annotations

import argparse
import base64
import dataclasses
import datetime as dt
import hashlib
import hmac
import json
import math
import os
import platform
import random
import re
import secrets
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path
from typing import Any, Callable

PROTOCOL_V3 = 196608
DURABILITY_KEYS = ("fsync", "synchronous_commit", "full_page_writes")


# ---------------------------------------------------------------------------
# Data models & durability disclosure
# ---------------------------------------------------------------------------

@dataclasses.dataclass(frozen=True)
class BenchSpec:
    name: str
    unit: str
    higher_is_better: bool
    description: str
    pgarbor_only: bool = False


BENCH_SPECS: tuple[BenchSpec, ...] = (
    BenchSpec("cold_start_ms", "ms", False, "Cold init + serve until SELECT 1 succeeds", pgarbor_only=True),
    BenchSpec("simple_select_qps", "qps", True, "Single-client simple SELECT 1 throughput"),
    BenchSpec("indexed_lookup_qps", "qps", True, "Single-client PK-indexed lookup throughput (extended protocol)"),
    BenchSpec("bulk_insert_rows_per_sec", "rows/s", True, "Multi-value bulk INSERT throughput"),
    BenchSpec("oltp_tps", "tps", True, "Read/write OLTP TPS (pgbench if available, else built-in wire client)"),
)


@dataclasses.dataclass(frozen=True)
class ParsedDsn:
    host: str
    port: int
    user: str
    password: str
    database: str


def parse_dsn(dsn: str) -> ParsedDsn:
    """Parse postgresql:// or postgres:// DSN using only stdlib urllib.parse."""
    parsed = urllib.parse.urlparse(dsn)
    if parsed.scheme not in ("postgres", "postgresql"):
        raise ValueError(f"Unsupported DSN scheme {parsed.scheme!r}; expected postgres:// or postgresql://")
    host = parsed.hostname or "127.0.0.1"
    port = parsed.port or 5432
    user = urllib.parse.unquote(parsed.username) if parsed.username else "postgres"
    password = urllib.parse.unquote(parsed.password) if parsed.password else ""
    db = urllib.parse.unquote(parsed.path.lstrip("/")) if parsed.path else "postgres"
    return ParsedDsn(host=host, port=port, user=user, password=password, database=db or "postgres")


def fmt_durability_compact(settings: dict[str, str] | None) -> str:
    if not settings:
        return "unavailable"
    return (
        f"fsync={settings.get('fsync', 'unknown')}, "
        f"sync={settings.get('synchronous_commit', 'unknown')}, "
        f"fpw={settings.get('full_page_writes', 'unknown')}"
    )


def evaluate_durability(
    pgarbor_info: dict[str, Any] | None,
    pg_info: dict[str, Any] | None,
) -> dict[str, Any]:
    """Compare live durability settings for both targets and produce verdict."""
    pa_s = (pgarbor_info or {}).get("settings", {})
    pg_s = (pg_info or {}).get("settings", {})
    if not pg_info:
        return {
            "compared": False,
            "apples_to_apples": None,
            "mismatches": [],
            "label": f"PGArbor only ({fmt_durability_compact(pa_s)})",
        }
    mismatches: list[str] = []
    for key in DURABILITY_KEYS:
        a = str(pa_s.get(key, "unknown")).strip().lower()
        b = str(pg_s.get(key, "unknown")).strip().lower()
        if a != b or a in ("unknown", "unavailable"):
            mismatches.append(f"{key}: pgarbor={a} vs pg={b}")
    ok = len(mismatches) == 0
    if ok:
        label = f"MATCH ({fmt_durability_compact(pa_s)})"
    else:
        label = "MISMATCH: " + "; ".join(mismatches)
    return {
        "compared": True,
        "apples_to_apples": ok,
        "mismatches": mismatches,
        "label": label,
    }


def _median(samples: list[float]) -> float | None:
    clean = [float(x) for x in samples if math.isfinite(x)]
    return float(statistics.median(clean)) if clean else None


def _fmt_num(val: float | None, unit: str) -> str:
    if val is None:
        return "n/a"
    if unit == "ms":
        return f"{val:.2f}" if val >= 10 else f"{val:.3f}"
    return f"{val:,.1f}"


def _fmt_speedup(spec: BenchSpec, pa_val: float | None, pg_val: float | None) -> str:
    if spec.pgarbor_only:
        return "pgarbor-only"
    if pa_val is None or pg_val is None or pa_val <= 0 or pg_val <= 0:
        return "n/a"
    ratio = pa_val / pg_val
    if spec.higher_is_better:
        return f"{ratio:.2f}x faster" if ratio >= 1.0 else f"{1.0 / ratio:.2f}x slower"
    return f"{1.0 / ratio:.2f}x faster" if ratio <= 1.0 else f"{ratio:.2f}x slower"


# ---------------------------------------------------------------------------
# Minimal stdlib PostgreSQL v3 wire protocol client (simple + extended + auth)
# ---------------------------------------------------------------------------

def _cstr(s: str) -> bytes:
    return s.encode("utf-8") + b"\x00"


def encode_startup(user: str, database: str) -> bytes:
    params = _cstr("user") + _cstr(user) + _cstr("database") + _cstr(database) + b"\x00"
    return struct.pack("!II", 8 + len(params), PROTOCOL_V3) + params


def _msg(tag: bytes, payload: bytes) -> bytes:
    return tag + struct.pack("!I", 4 + len(payload)) + payload


def encode_simple_query(sql: str) -> bytes:
    return _msg(b"Q", _cstr(sql))


def encode_parse(stmt_name: str, sql: str, param_oids: tuple[int, ...] = ()) -> bytes:
    body = _cstr(stmt_name) + _cstr(sql) + struct.pack("!H", len(param_oids))
    for oid in param_oids:
        body += struct.pack("!I", oid)
    return _msg(b"P", body)


def encode_bind(portal: str, stmt_name: str, params: tuple[str | None, ...]) -> bytes:
    body = _cstr(portal) + _cstr(stmt_name) + struct.pack("!HH", 0, len(params))
    for p in params:
        if p is None:
            body += struct.pack("!i", -1)
        else:
            raw = p.encode("utf-8")
            body += struct.pack("!i", len(raw)) + raw
    body += struct.pack("!H", 0)
    return _msg(b"B", body)


def encode_execute(portal: str = "", max_rows: int = 0) -> bytes:
    return _msg(b"E", _cstr(portal) + struct.pack("!I", max_rows))


def encode_sync() -> bytes:
    return _msg(b"S", b"")


def parse_error_fields(payload: bytes) -> dict[str, str]:
    out: dict[str, str] = {}
    i = 0
    while i < len(payload) and payload[i] != 0:
        code = chr(payload[i])
        end = payload.find(b"\x00", i + 1)
        if end == -1:
            break
        out[code] = payload[i + 1 : end].decode("utf-8", errors="replace")
        i = end + 1
    return out


def parse_data_row(payload: bytes) -> list[str | None]:
    ncols = struct.unpack("!H", payload[:2])[0]
    off = 2
    row: list[str | None] = []
    for _ in range(ncols):
        flen = struct.unpack("!i", payload[off : off + 4])[0]
        off += 4
        if flen < 0:
            row.append(None)
        else:
            row.append(payload[off : off + flen].decode("utf-8", errors="replace"))
            off += flen
    return row


def compute_md5_password(user: str, password: str, salt: bytes) -> str:
    inner = hashlib.md5((password + user).encode("utf-8")).hexdigest().encode("ascii")
    outer = hashlib.md5(inner + salt).hexdigest()
    return "md5" + outer


def _scram_xor(a: bytes, b: bytes) -> bytes:
    return bytes(x ^ y for x, y in zip(a, b))


def _scram_parse_kv(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for part in text.split(","):
        if "=" in part:
            k, v = part.split("=", 1)
            out[k] = v
    return out


class PgWireError(RuntimeError):
    def __init__(self, message: str, sqlstate: str | None = None) -> None:
        super().__init__(f"[{sqlstate}] {message}" if sqlstate else message)
        self.sqlstate = sqlstate


class PgWireClient:
    """Minimal stdlib PostgreSQL v3 TCP client supporting simple & extended queries."""

    def __init__(self, dsn: str | ParsedDsn, timeout: float = 15.0) -> None:
        self.dsn = parse_dsn(dsn) if isinstance(dsn, str) else dsn
        self.sock = socket.create_connection((self.dsn.host, self.dsn.port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self._buf = bytearray()
        self._authenticate()

    def _recv_exact(self, n: int) -> bytes:
        while len(self._buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("Unexpected EOF from PostgreSQL wire server")
            self._buf.extend(chunk)
        data = bytes(self._buf[:n])
        del self._buf[:n]
        return data

    def _recv_msg(self) -> tuple[str, bytes]:
        hdr = self._recv_exact(5)
        tag = chr(hdr[0])
        length = struct.unpack("!I", hdr[1:5])[0]
        if length < 4:
            raise PgWireError(f"Malformed message length {length} for tag {tag!r}")
        payload = self._recv_exact(length - 4) if length > 4 else b""
        return tag, payload

    def _send_password(self, value: str) -> None:
        self.sock.sendall(_msg(b"p", _cstr(value)))

    def _scram_sha256_auth(self, mechs_payload: bytes) -> None:
        mechs = [m.decode("ascii", errors="replace") for m in mechs_payload.split(b"\x00") if m]
        if "SCRAM-SHA-256" not in mechs:
            raise PgWireError(f"Unsupported SASL mechanisms: {mechs}")
        client_nonce = base64.b64encode(secrets.token_bytes(18)).decode("ascii")
        client_first_bare = f"n=,r={client_nonce}"
        client_first = f"n,,{client_first_bare}".encode("utf-8")
        sasl_init = _cstr("SCRAM-SHA-256") + struct.pack("!i", len(client_first)) + client_first
        self.sock.sendall(_msg(b"p", sasl_init))

        tag, payload = self._recv_msg()
        if tag == "E":
            err = parse_error_fields(payload)
            raise PgWireError(err.get("M", "SCRAM failed"), err.get("C"))
        if tag != "R" or struct.unpack("!I", payload[:4])[0] != 11:
            raise PgWireError("Expected AuthenticationSASLContinue")
        server_first = payload[4:].decode("utf-8")
        sf = _scram_parse_kv(server_first)
        nonce = sf["r"]
        if not nonce.startswith(client_nonce):
            raise PgWireError("SCRAM server nonce did not preserve client nonce")
        salt = base64.b64decode(sf["s"])
        iters = int(sf["i"])
        salted = hashlib.pbkdf2_hmac("sha256", self.dsn.password.encode("utf-8"), salt, iters)
        client_key = hmac.new(salted, b"Client Key", hashlib.sha256).digest()
        stored_key = hashlib.sha256(client_key).digest()
        server_key = hmac.new(salted, b"Server Key", hashlib.sha256).digest()
        client_final_no_proof = f"c=biws,r={nonce}"
        auth_message = f"{client_first_bare},{server_first},{client_final_no_proof}".encode("utf-8")
        client_sig = hmac.new(stored_key, auth_message, hashlib.sha256).digest()
        proof = base64.b64encode(_scram_xor(client_key, client_sig)).decode("ascii")
        client_final = f"{client_final_no_proof},p={proof}".encode("utf-8")
        expected_server_sig = base64.b64encode(hmac.new(server_key, auth_message, hashlib.sha256).digest()).decode("ascii")
        self.sock.sendall(_msg(b"p", client_final))

        tag, payload = self._recv_msg()
        if tag == "E":
            err = parse_error_fields(payload)
            raise PgWireError(err.get("M", "SCRAM verification failed"), err.get("C"))
        if tag != "R" or struct.unpack("!I", payload[:4])[0] != 12:
            raise PgWireError("Expected AuthenticationSASLFinal")
        final_kv = _scram_parse_kv(payload[4:].decode("utf-8"))
        if not hmac.compare_digest(final_kv.get("v", ""), expected_server_sig):
            raise PgWireError("SCRAM server signature mismatch")

    def _authenticate(self) -> None:
        self.sock.sendall(encode_startup(self.dsn.user, self.dsn.database))
        while True:
            tag, payload = self._recv_msg()
            if tag == "R":
                code = struct.unpack("!I", payload[:4])[0]
                if code == 0:
                    continue
                if code == 3:
                    self._send_password(self.dsn.password)
                elif code == 5:
                    self._send_password(compute_md5_password(self.dsn.user, self.dsn.password, payload[4:8]))
                elif code == 10:
                    self._scram_sha256_auth(payload[4:])
                else:
                    raise PgWireError(f"Unsupported PostgreSQL auth code: {code}")
            elif tag == "E":
                err = parse_error_fields(payload)
                raise PgWireError(err.get("M", "startup failed"), err.get("C"))
            elif tag == "Z":
                return

    def _drain_until_ready(self) -> tuple[list[list[str | None]], str]:
        rows: list[list[str | None]] = []
        cmd_tag = ""
        err_msg: str | None = None
        err_code: str | None = None
        while True:
            tag, payload = self._recv_msg()
            if tag == "D":
                rows.append(parse_data_row(payload))
            elif tag == "C":
                cmd_tag = payload.rstrip(b"\x00").decode("utf-8", errors="replace")
            elif tag == "E":
                err = parse_error_fields(payload)
                err_code = err.get("C")
                err_msg = err.get("M", "query error")
            elif tag == "Z":
                if err_msg is not None:
                    raise PgWireError(err_msg, err_code)
                return rows, cmd_tag

    def query(self, sql: str) -> list[list[str | None]]:
        self.sock.sendall(encode_simple_query(sql))
        rows, _ = self._drain_until_ready()
        return rows

    def prepare(self, name: str, sql: str, param_oids: tuple[int, ...] = ()) -> None:
        self.sock.sendall(encode_parse(name, sql, param_oids) + encode_sync())
        self._drain_until_ready()

    def exec_prepared(self, name: str, params: tuple[str | None, ...]) -> list[list[str | None]]:
        self.sock.sendall(encode_bind("", name, params) + encode_execute("", 0) + encode_sync())
        rows, _ = self._drain_until_ready()
        return rows

    def close(self) -> None:
        try:
            self.sock.sendall(_msg(b"X", b""))
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass

    def __enter__(self) -> "PgWireClient":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


# ---------------------------------------------------------------------------
# Server lifecycle & metadata
# ---------------------------------------------------------------------------

def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_ready(dsn: str, timeout_s: float = 20.0) -> None:
    deadline = time.perf_counter() + timeout_s
    last_err: Exception | None = None
    while time.perf_counter() < deadline:
        try:
            with PgWireClient(dsn, timeout=2.0) as client:
                client.query("SELECT 1")
            return
        except Exception as exc:
            last_err = exc
            time.sleep(0.01)
    raise RuntimeError(f"Server at {dsn} did not become ready within {timeout_s}s: {last_err}")


def start_pgarbor(binary: str, db_path: str, port: int, fsync: str, sync_commit: str) -> subprocess.Popen[bytes]:
    return subprocess.Popen(
        [
            binary,
            "serve",
            db_path,
            "--host", "127.0.0.1",
            "--port", str(port),
            "--auth", "trust",
            "-c", f"fsync={fsync}",
            "-c", f"synchronous_commit={sync_commit}",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )


def stop_proc(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def query_server_info(dsn: str) -> dict[str, Any]:
    info: dict[str, Any] = {"server_version": "unknown", "settings": {}}
    with PgWireClient(dsn, timeout=10.0) as client:
        for key in ("server_version", *DURABILITY_KEYS):
            try:
                rows = client.query(f"SHOW {key}")
                val = rows[0][0] if rows and rows[0] and rows[0][0] is not None else "unknown"
            except Exception:
                val = "unavailable"
            if key == "server_version":
                info["server_version"] = val
            else:
                info["settings"][key] = val
    return info


def parse_pgbench_tps(output: str) -> float | None:
    """Parse `tps = 1234.567890 (...)` from pgbench stdout."""
    m = re.search(r"^\s*tps\s*=\s*([0-9]+(?:\.[0-9]+)?)", output, re.MULTILINE)
    return float(m.group(1)) if m else None


def find_pgarbor_bin(explicit: str | None) -> str | None:
    if explicit:
        return explicit
    found = shutil.which("pgarbor")
    if found:
        return found
    for cand in ("target/release/pgarbor", "target/debug/pgarbor"):
        if Path(cand).is_file():
            return str(Path(cand).resolve())
    return None


# ---------------------------------------------------------------------------
# Benchmark runners
# ---------------------------------------------------------------------------

def _bench_cold_start(pgarbor_bin: str, fsync: str, sync_commit: str, runs: int) -> list[float]:
    samples: list[float] = []
    for _ in range(runs):
        with tempfile.TemporaryDirectory(prefix="pgarbor-bench-cold-") as td:
            db = os.path.join(td, "cold.pga")
            port = pick_free_port()
            dsn = f"postgres://postgres@127.0.0.1:{port}/postgres"
            t0 = time.perf_counter()
            subprocess.check_call([pgarbor_bin, "init", db], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            proc = start_pgarbor(pgarbor_bin, db, port, fsync, sync_commit)
            try:
                wait_ready(dsn)
                samples.append((time.perf_counter() - t0) * 1000.0)
            finally:
                stop_proc(proc)
    return samples


def _bench_simple_select(dsn: str, runs: int, duration_s: float) -> list[float]:
    samples: list[float] = []
    with PgWireClient(dsn) as client:
        client.query("SELECT 1")
        for _ in range(runs):
            n = 0
            t0 = time.perf_counter()
            deadline = t0 + duration_s
            while time.perf_counter() < deadline:
                client.query("SELECT 1")
                n += 1
            samples.append(n / max(time.perf_counter() - t0, 1e-9))
    return samples


def _bench_indexed_lookup(dsn: str, rows: int, runs: int, duration_s: float) -> list[float]:
    samples: list[float] = []
    with PgWireClient(dsn) as client:
        client.query("DROP TABLE IF EXISTS bench_kv")
        client.query("CREATE TABLE bench_kv (id int PRIMARY KEY, val text)")
        chunk = 1000
        for start in range(1, rows + 1, chunk):
            end = min(start + chunk, rows + 1)
            vals = ",".join(f"({i},'v{i}')" for i in range(start, end))
            client.query(f"INSERT INTO bench_kv (id, val) VALUES {vals}")
        try:
            client.query("ANALYZE bench_kv")
        except PgWireError:
            pass
        client.prepare("kv_lookup", "SELECT id, val FROM bench_kv WHERE id = $1")
        client.exec_prepared("kv_lookup", ("1",))
        rng = random.Random(42)
        for _ in range(runs):
            n = 0
            t0 = time.perf_counter()
            deadline = t0 + duration_s
            while time.perf_counter() < deadline:
                client.exec_prepared("kv_lookup", (str(rng.randint(1, rows)),))
                n += 1
            samples.append(n / max(time.perf_counter() - t0, 1e-9))
        client.query("DROP TABLE IF EXISTS bench_kv")
    return samples


def _bench_bulk_insert(dsn: str, rows: int, runs: int) -> list[float]:
    samples: list[float] = []
    chunk = 1000
    batches = [
        f"INSERT INTO bench_bulk (id, val) VALUES " + ",".join(f"({i},'row{i}')" for i in range(s, min(s + chunk, rows + 1)))
        for s in range(1, rows + 1, chunk)
    ]
    with PgWireClient(dsn) as client:
        for _ in range(runs):
            client.query("DROP TABLE IF EXISTS bench_bulk")
            client.query("CREATE TABLE bench_bulk (id int, val text)")
            t0 = time.perf_counter()
            for sql in batches:
                client.query(sql)
            elapsed = max(time.perf_counter() - t0, 1e-9)
            samples.append(rows / elapsed)
        client.query("DROP TABLE IF EXISTS bench_bulk")
    return samples


def _bench_oltp_pgbench(dsn: str, pgbench_bin: str, clients: int, runs: int, duration_s: float) -> list[float]:
    p = parse_dsn(dsn)
    env = os.environ.copy()
    if p.password:
        env["PGPASSWORD"] = p.password
    secs = max(1, int(round(duration_s)))
    base = [pgbench_bin, "-h", p.host, "-p", str(p.port), "-U", p.user, p.database]
    subprocess.check_call([*base, "-i", "-s", "1", "-q"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    samples: list[float] = []
    for _ in range(runs):
        out = subprocess.check_output(
            [*base, "-c", str(clients), "-j", str(min(clients, os.cpu_count() or 1)), "-T", str(secs), "-r"],
            env=env,
            text=True,
            stderr=subprocess.STDOUT,
        )
        tps = parse_pgbench_tps(out)
        if tps is not None:
            samples.append(tps)
    return samples


def _bench_oltp_wire(dsn: str, clients: int, runs: int, duration_s: float) -> list[float]:
    n_accts = 1000
    with PgWireClient(dsn) as setup:
        setup.query("DROP TABLE IF EXISTS bench_oltp_hist")
        setup.query("DROP TABLE IF EXISTS bench_oltp_acct")
        setup.query("CREATE TABLE bench_oltp_acct (aid int PRIMARY KEY, bal int NOT NULL)")
        setup.query("CREATE TABLE bench_oltp_hist (hid serial PRIMARY KEY, aid int NOT NULL, delta int NOT NULL)")
        vals = ",".join(f"({i}, 1000)" for i in range(1, n_accts + 1))
        setup.query(f"INSERT INTO bench_oltp_acct (aid, bal) VALUES {vals}")

    samples: list[float] = []
    for r in range(runs):
        barrier = threading.Barrier(clients)
        counts = [0] * clients
        errors: list[Exception] = []

        def worker(wid: int) -> None:
            try:
                rng = random.Random(1000 + r * 37 + wid)
                with PgWireClient(dsn, timeout=15.0) as c:
                    c.prepare("upd", "UPDATE bench_oltp_acct SET bal = bal + $1 WHERE aid = $2")
                    c.prepare("sel", "SELECT bal FROM bench_oltp_acct WHERE aid = $1")
                    c.prepare("ins", "INSERT INTO bench_oltp_hist (aid, delta) VALUES ($1, $2)")
                    barrier.wait(timeout=15.0)
                    done = 0
                    end_t = time.perf_counter() + duration_s
                    while time.perf_counter() < end_t:
                        aid = str(rng.randint(1, n_accts))
                        delta = str(rng.randint(-100, 100))
                        c.query("BEGIN")
                        c.exec_prepared("upd", (delta, aid))
                        c.exec_prepared("sel", (aid,))
                        c.exec_prepared("ins", (aid, delta))
                        c.query("COMMIT")
                        done += 1
                    counts[wid] = done
            except Exception as exc:
                errors.append(exc)

        t0 = time.perf_counter()
        threads = [threading.Thread(target=worker, args=(i,)) for i in range(clients)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        elapsed = max(time.perf_counter() - t0, 1e-9)
        if errors:
            raise RuntimeError(f"OLTP worker failed: {errors[0]}")
        samples.append(sum(counts) / elapsed)

    with PgWireClient(dsn) as cleanup:
        cleanup.query("DROP TABLE IF EXISTS bench_oltp_hist")
        cleanup.query("DROP TABLE IF EXISTS bench_oltp_acct")
    return samples


def build_report(
    pgarbor_samples: dict[str, list[float]],
    pg_samples: dict[str, list[float]],
    pgarbor_info: dict[str, Any],
    pg_info: dict[str, Any] | None,
    config: dict[str, Any],
) -> dict[str, Any]:
    durability = evaluate_durability(pgarbor_info, pg_info)
    rows: list[dict[str, Any]] = []
    for spec in BENCH_SPECS:
        pa_raw = pgarbor_samples.get(spec.name, [])
        pg_raw = [] if spec.pgarbor_only else pg_samples.get(spec.name, [])
        pa_med = _median(pa_raw)
        pg_med = None if spec.pgarbor_only else _median(pg_raw)
        ratio = None if (spec.pgarbor_only or pa_med is None or not pg_med) else (pa_med / pg_med)
        rows.append({
            "name": spec.name,
            "unit": spec.unit,
            "higher_is_better": spec.higher_is_better,
            "description": spec.description,
            "pgarbor_only": spec.pgarbor_only,
            "pgarbor_median": pa_med,
            "pg_median": pg_med,
            "ratio_pgarbor_over_pg": ratio,
            "comparison": _fmt_speedup(spec, pa_med, pg_med),
            "pgarbor_samples": pa_raw,
            "pg_samples": pg_raw,
            "durability_verdict": durability["label"],
            "apples_to_apples": durability["apples_to_apples"],
        })
    return {
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "hardware": {
            "os": platform.platform(),
            "machine": platform.machine(),
            "python_version": platform.python_version(),
            "cpu_count": os.cpu_count(),
        },
        "config": config,
        "servers": {"pgarbor": pgarbor_info, "postgres": pg_info},
        "durability": durability,
        "results": rows,
    }


def render_markdown(report: dict[str, Any]) -> str:
    dur = report["durability"]
    pa = report["servers"]["pgarbor"]
    pg = report["servers"]["postgres"]
    cfg = report["config"]
    lines = [
        "### PGArbor vs PostgreSQL Benchmark",
        "",
        f"- **Timestamp (UTC):** {report['timestamp_utc']}",
        f"- **Host:** {report['hardware']['os']} ({report['hardware']['machine']}, {report['hardware']['cpu_count']} logical CPUs, Python {report['hardware']['python_version']})",
        f"- **Workload:** runs={cfg['runs']}, rows={cfg['rows']}, clients={cfg['clients']}, duration={cfg['duration']}s, oltp_driver=`{cfg['oltp_driver']}`",
        f"- **PGArbor ({pa.get('server_version', 'unknown')}):** `{fmt_durability_compact(pa.get('settings'))}`",
    ]
    if pg:
        lines.append(f"- **PostgreSQL ({pg.get('server_version', 'unknown')}):** `{fmt_durability_compact(pg.get('settings'))}`")
    else:
        lines.append("- **PostgreSQL:** not provided (PGArbor-only run)")
    banner = "YES (apples-to-apples)" if dur["apples_to_apples"] else ("NO — NOT apples-to-apples" if dur["compared"] else "n/a (single server)")
    lines.append(f"- **Durability Parity:** **{banner}** — {dur['label']}")
    lines.extend([
        "",
        "| Benchmark | Unit | PGArbor (med) | PostgreSQL (med) | Comparison | Durability |",
        "| --- | --- | ---: | ---: | --- | --- |",
    ])
    short_dur = (
        "pgarbor-only"
        if not dur["compared"]
        else ("MATCH" if dur["apples_to_apples"] else "MISMATCH")
    )
    for row in report["results"]:
        lines.append(
            f"| `{row['name']}` | {row['unit']} | "
            f"{_fmt_num(row['pgarbor_median'], row['unit'])} | "
            f"{_fmt_num(row['pg_median'], row['unit'])} | "
            f"{row['comparison']} | {short_dur} |"
        )
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# Offline self-test (mock TCP PG wire server)
# ---------------------------------------------------------------------------

def _start_mock_pg_server(auth_mode: str, durability: dict[str, str], password: str = "secret") -> tuple[socket.socket, int, threading.Thread]:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(8)
    port = int(srv.getsockname()[1])
    stop_flag = threading.Event()

    def recv_exact(conn: socket.socket, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = conn.recv(n - len(buf))
            if not chunk:
                return b""
            buf.extend(chunk)
        return bytes(buf)

    def send_row(conn: socket.socket, values: list[str]) -> None:
        body = struct.pack("!H", len(values))
        for v in values:
            b = v.encode("utf-8")
            body += struct.pack("!i", len(b)) + b
        conn.sendall(_msg(b"D", body))

    def handle(conn: socket.socket) -> None:
        with conn:
            hdr = recv_exact(conn, 8)
            if len(hdr) < 8:
                return
            slen = struct.unpack("!I", hdr[:4])[0]
            _startup = recv_exact(conn, slen - 8)
            if auth_mode == "md5":
                salt = b"\x01\x02\x03\x04"
                conn.sendall(_msg(b"R", struct.pack("!I", 5) + salt))
                tag = recv_exact(conn, 5)
                plen = struct.unpack("!I", tag[1:5])[0]
                got = recv_exact(conn, plen - 4).rstrip(b"\x00").decode("ascii")
                assert got == compute_md5_password("postgres", password, salt)
            elif auth_mode == "scram":
                conn.sendall(_msg(b"R", struct.pack("!I", 10) + _cstr("SCRAM-SHA-256") + b"\x00"))
                tag = recv_exact(conn, 5)
                plen = struct.unpack("!I", tag[1:5])[0]
                init = recv_exact(conn, plen - 4)
                cfirst = init.split(b"\x00", 1)[1][4:].decode("utf-8").split(",", 2)[2]
                cnonce = _scram_parse_kv(cfirst)["r"]
                full_nonce = cnonce + "srvnonce"
                salt = b"0123456789abcdef"
                sf = f"r={full_nonce},s={base64.b64encode(salt).decode('ascii')},i=4096"
                conn.sendall(_msg(b"R", struct.pack("!I", 11) + sf.encode("utf-8")))
                tag = recv_exact(conn, 5)
                plen = struct.unpack("!I", tag[1:5])[0]
                cfinal = recv_exact(conn, plen - 4).decode("utf-8")
                salted = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, 4096)
                skey = hmac.new(salted, b"Server Key", hashlib.sha256).digest()
                auth_msg = f"{cfirst},{sf},{cfinal.rsplit(',p=', 1)[0]}".encode("utf-8")
                ssig = base64.b64encode(hmac.new(skey, auth_msg, hashlib.sha256).digest()).decode("ascii")
                conn.sendall(_msg(b"R", struct.pack("!I", 12) + f"v={ssig}".encode("utf-8")))
            conn.sendall(_msg(b"R", struct.pack("!I", 0)))
            conn.sendall(_msg(b"Z", b"I"))

            while True:
                hdr = recv_exact(conn, 5)
                if not hdr:
                    return
                tag = chr(hdr[0])
                mlen = struct.unpack("!I", hdr[1:5])[0]
                body = recv_exact(conn, mlen - 4) if mlen > 4 else b""
                if tag == "X":
                    return
                if tag == "Q":
                    sql = body.rstrip(b"\x00").decode("utf-8").strip().lower()
                    if sql.startswith("show "):
                        key = sql[5:].strip()
                        val = durability.get(key, "18.7" if key == "server_version" else "unknown")
                        send_row(conn, [val])
                    elif sql.startswith("select"):
                        send_row(conn, ["1"])
                    conn.sendall(_msg(b"C", _cstr("OK")))
                    conn.sendall(_msg(b"Z", b"I"))
                elif tag == "E":
                    send_row(conn, ["1", "v1"])
                    conn.sendall(_msg(b"C", _cstr("SELECT 1")))
                elif tag == "S":
                    conn.sendall(_msg(b"Z", b"I"))

    def accept_loop() -> None:
        while not stop_flag.is_set():
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            threading.Thread(target=handle, args=(conn,), daemon=True).start()

    thread = threading.Thread(target=accept_loop, daemon=True)
    thread.start()
    return srv, port, thread


def run_self_test() -> int:
    # 1. DSN parsing
    d = parse_dsn("postgresql://alice:p%40ss@127.0.0.1:5439/app%20db")
    assert (d.host, d.port, d.user, d.password, d.database) == ("127.0.0.1", 5439, "alice", "p@ss", "app db")

    # 2. pgbench parser
    assert parse_pgbench_tps("tps = 1234.567890 (without initial connection time)\n") == 1234.56789

    # 3. Durability parity checks
    same = evaluate_durability(
        {"settings": {"fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"}},
        {"settings": {"fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"}},
    )
    assert same["apples_to_apples"] is True and same["label"].startswith("MATCH")
    diff = evaluate_durability(
        {"settings": {"fsync": "off", "synchronous_commit": "off", "full_page_writes": "on"}},
        {"settings": {"fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"}},
    )
    assert diff["apples_to_apples"] is False and "MISMATCH" in diff["label"]

    # 4. Live mock wire server across trust, md5, scram-sha-256
    dur_cfg = {"server_version": "18.7-mock", "fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"}
    for mode in ("trust", "md5", "scram"):
        srv, port, _t = _start_mock_pg_server(mode, dur_cfg, password="secret")
        try:
            dsn = f"postgres://postgres:secret@127.0.0.1:{port}/postgres"
            info = query_server_info(dsn)
            assert info["server_version"] == "18.7-mock"
            assert info["settings"] == {"fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"}
            with PgWireClient(dsn) as client:
                assert client.query("SELECT 1") == [["1"]]
                client.prepare("p1", "SELECT id, val FROM bench_kv WHERE id = $1")
                assert client.exec_prepared("p1", ("1",)) == [["1", "v1"]]
        finally:
            srv.close()

    # 5. Markdown + JSON report formatting
    rep = build_report(
        {"cold_start_ms": [38.0], "simple_select_qps": [2000.0], "indexed_lookup_qps": [1500.0], "bulk_insert_rows_per_sec": [50000.0], "oltp_tps": [420.0]},
        {"simple_select_qps": [1800.0], "indexed_lookup_qps": [1200.0], "bulk_insert_rows_per_sec": [40000.0], "oltp_tps": [400.0]},
        {"server_version": "pgarbor-test", "settings": {"fsync": "off", "synchronous_commit": "off", "full_page_writes": "on"}},
        {"server_version": "18.7", "settings": {"fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"}},
        {"runs": 1, "rows": 1000, "clients": 4, "duration": 1.0, "oltp_driver": "builtin-wire"},
    )
    md = render_markdown(rep)
    assert "NOT apples-to-apples" in md
    assert "fsync=off" in md and "fsync=on" in md
    assert "| `oltp_tps` |" in md
    encoded = json.dumps(rep)
    assert '"apples_to_apples": false' in encoded
    print("bench_vs_postgres.py --self-test: PASS (DSN, pgbench, durability, trust/md5/scram wire, markdown/JSON)")
    return 0


def run_target_suite(dsn: str, rows: int, clients: int, runs: int, duration_s: float, use_pgbench: str | None) -> dict[str, list[float]]:
    out: dict[str, list[float]] = {}
    out["simple_select_qps"] = _bench_simple_select(dsn, runs, duration_s)
    out["indexed_lookup_qps"] = _bench_indexed_lookup(dsn, rows, runs, duration_s)
    out["bulk_insert_rows_per_sec"] = _bench_bulk_insert(dsn, rows, runs)
    if use_pgbench:
        out["oltp_tps"] = _bench_oltp_pgbench(dsn, use_pgbench, clients, runs, duration_s)
    else:
        out["oltp_tps"] = _bench_oltp_wire(dsn, clients, runs, duration_s)
    return out


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pgarbor-bin", help="Path to pgarbor binary")
    parser.add_argument("--pgarbor-dsn", help="Existing PGArbor server DSN (skips spawning server)")
    parser.add_argument("--pg-dsn", help="Target PostgreSQL DSN for head-to-head comparison")
    parser.add_argument("--fsync", choices=("on", "off"), default="on", help="fsync setting for spawned pgarbor serve")
    parser.add_argument("--synchronous-commit", choices=("on", "off", "local"), default="on")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--rows", type=int, default=10000)
    parser.add_argument("--clients", type=int, default=4)
    parser.add_argument("--duration", type=float, default=2.0)
    parser.add_argument("--no-pgbench", action="store_true", help="Always use built-in wire client for OLTP TPS")
    parser.add_argument("--json", help="Write JSON report to path (or '-' for stdout JSON only)")
    parser.add_argument("--markdown", help="Write Markdown report to path")
    parser.add_argument("--self-test", action="store_true", help="Run offline unit tests and exit")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    pgarbor_bin = find_pgarbor_bin(args.pgarbor_bin)
    if not args.pgarbor_dsn and not pgarbor_bin:
        parser.error("Pass --pgarbor-bin or --pgarbor-dsn (no pgarbor binary found)")

    pgbench_bin = None if args.no_pgbench else shutil.which("pgbench")
    oltp_driver = "pgbench" if pgbench_bin else "builtin-wire"
    cfg = {
        "runs": args.runs,
        "rows": args.rows,
        "clients": args.clients,
        "duration": args.duration,
        "oltp_driver": oltp_driver,
    }

    pa_samples: dict[str, list[float]] = {}
    pg_samples: dict[str, list[float]] = {}
    if pgarbor_bin:
        pa_samples["cold_start_ms"] = _bench_cold_start(pgarbor_bin, args.fsync, args.synchronous_commit, args.runs)

    proc: subprocess.Popen[bytes] | None = None
    td_obj: tempfile.TemporaryDirectory[str] | None = None
    try:
        if args.pgarbor_dsn:
            pa_dsn = args.pgarbor_dsn
        else:
            assert pgarbor_bin is not None
            td_obj = tempfile.TemporaryDirectory(prefix="pgarbor-bench-")
            db_path = os.path.join(td_obj.name, "bench.pga")
            port = pick_free_port()
            pa_dsn = f"postgres://postgres@127.0.0.1:{port}/postgres"
            subprocess.check_call([pgarbor_bin, "init", db_path], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            proc = start_pgarbor(pgarbor_bin, db_path, port, args.fsync, args.synchronous_commit)
            wait_ready(pa_dsn)

        pa_info = query_server_info(pa_dsn)
        pg_info = query_server_info(args.pg_dsn) if args.pg_dsn else None

        # Print durability settings prominently BEFORE running benchmarks.
        dur = evaluate_durability(pa_info, pg_info)
        print(f"PGArbor durability:    {fmt_durability_compact(pa_info.get('settings'))}", file=sys.stderr)
        if pg_info:
            print(f"PostgreSQL durability: {fmt_durability_compact(pg_info.get('settings'))}", file=sys.stderr)
        print(f"Durability parity:     {dur['label']}", file=sys.stderr)

        pa_samples.update(run_target_suite(pa_dsn, args.rows, args.clients, args.runs, args.duration, pgbench_bin))
        if args.pg_dsn:
            pg_samples = run_target_suite(args.pg_dsn, args.rows, args.clients, args.runs, args.duration, pgbench_bin)
    finally:
        if proc is not None:
            stop_proc(proc)
        if td_obj is not None:
            td_obj.cleanup()

    report = build_report(pa_samples, pg_samples, pa_info, pg_info, cfg)
    md = render_markdown(report)
    if args.markdown:
        Path(args.markdown).write_text(md, encoding="utf-8")
    if args.json == "-":
        print(json.dumps(report, indent=2))
    else:
        if args.json:
            Path(args.json).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(md, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
