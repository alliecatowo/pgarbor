#!/usr/bin/env python3
"""Reproducible head-to-head benchmark suite comparing PGArbor vs PostgreSQL 18.7.

Usage:
    # Self-test (no psycopg or live server required):
    python3 scripts/bench_vs_pg.py --self-test

    # Live head-to-head run (requires psycopg v3):
    uv run --no-project --with 'psycopg[binary]' python3 scripts/bench_vs_pg.py \\
        --pgarbor-bin target/release/pgarbor \\
        --pg-dsn postgresql://postgres:postgres@127.0.0.1:54321/postgres \\
        --runs 3 \\
        --json bench-results.json

    # Include durable group-commit TPS benchmarks (fsync=on, synchronous_commit=on):
    uv run --no-project --with 'psycopg[binary]' python3 scripts/bench_vs_pg.py \\
        --pgarbor-bin target/release/pgarbor \\
        --durable \\
        --runs 3

All benchmark runs disclose hardware, OS, Python/psycopg versions, server versions,
and live durability settings (SHOW fsync / SHOW synchronous_commit / SHOW full_page_writes)
per RFC 001 §12.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import dataclasses
import datetime as dt
import json
import math
import multiprocessing
import os
import pickle
import platform
import random
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple


# ---------------------------------------------------------------------------
# Data structures & statistics helpers (import-free, exercised by --self-test)
# ---------------------------------------------------------------------------

@dataclasses.dataclass(frozen=True)
class BenchSpec:
    name: str
    unit: str            # "ms", "qps", or "tps"
    higher_is_better: bool
    description: str
    pgarbor_only: bool = False


BENCH_SPECS: List[BenchSpec] = [
    BenchSpec("init_and_ready", "ms", False, "Cold init + server ready until SELECT 1", pgarbor_only=True),
    BenchSpec("bulk_insert_50k_multi_val", "ms", False, "Single multi-value INSERT of 50,000 rows"),
    BenchSpec("serial_insert_5k_multi_val", "ms", False, "Single multi-value INSERT of 5,000 SERIAL rows"),
    BenchSpec("delete_200k", "ms", False, "DELETE FROM table with 200,000 rows"),
    BenchSpec("add_pk_100k", "ms", False, "ALTER TABLE ADD PRIMARY KEY on 100,000 rows"),
    BenchSpec("order_desc_limit1", "ms", False, "ORDER BY id DESC LIMIT 1 on 100k PK table"),
    BenchSpec("max_id", "ms", False, "SELECT max(id) on 100k PK table"),
    BenchSpec("agg_100k", "ms", False, "SELECT count(*), sum(id) FROM 100k PK table"),
    BenchSpec("hash_join_agg_20kx40k", "ms", False, "Hash join + aggregate 20k x 40k rows"),
    BenchSpec("point_lookup_1c_prepared", "qps", True, "1-client prepared point lookup throughput"),
    BenchSpec("point_lookup_1c_simple", "qps", True, "1-client simple-protocol point lookup throughput"),
    BenchSpec("point_lookup_8c_prepared", "qps", True, "8-client concurrent prepared point lookup throughput"),
    BenchSpec("pgvector_hnsw_build_and_search", "ms", False, "2,000x64-d cosine HNSW build + 50 top-10 queries"),
    BenchSpec("branch_create", "ms", False, "Instant branch creation via pgarbor_create_branch", pgarbor_only=True),
]

DURABLE_BENCH_SPECS: Tuple[BenchSpec, ...] = (
    BenchSpec(
        "commit_1c_durable",
        "tps",
        True,
        "1-client durable single-row INSERT commit TPS (fsync=on, synchronous_commit=on)",
    ),
    BenchSpec(
        "commit_8c_durable",
        "tps",
        True,
        "8-client concurrent durable single-row INSERT commit TPS (fsync=on, synchronous_commit=on)",
    ),
)

SPEC_BY_NAME: Dict[str, BenchSpec] = {s.name: s for s in BENCH_SPECS}
ALL_SPEC_BY_NAME: Dict[str, BenchSpec] = {s.name: s for s in (*BENCH_SPECS, *DURABLE_BENCH_SPECS)}


def compute_median(samples: Sequence[float]) -> Optional[float]:
    clean = [float(x) for x in samples if x is not None and math.isfinite(x)]
    if not clean:
        return None
    return float(statistics.median(clean))


def compute_ratio(pgarbor_val: Optional[float], pg_val: Optional[float]) -> Optional[float]:
    """Return PGArbor / PG ratio (None if either side missing or PG <= 0)."""
    if pgarbor_val is None or pg_val is None:
        return None
    if not (math.isfinite(pgarbor_val) and math.isfinite(pg_val)) or pg_val <= 0.0:
        return None
    return pgarbor_val / pg_val


def interpret_ratio(spec: BenchSpec, ratio: Optional[float]) -> str:
    """Short human-readable comparison note."""
    if spec.pgarbor_only:
        return "PGArbor-only"
    if ratio is None or ratio <= 0.0:
        return "n/a"
    if spec.higher_is_better:
        if ratio >= 1.0:
            return f"{ratio:.2f}x faster"
        return f"{1.0 / ratio:.2f}x slower"
    # lower is better (latency)
    if ratio <= 1.0:
        return f"{1.0 / ratio:.2f}x faster"
    return f"{ratio:.2f}x slower"


def fmt_value(val: Optional[float], unit: str) -> str:
    if val is None:
        return "n/a"
    if unit in ("qps", "tps"):
        return f"{val:,.1f}"
    if val >= 100.0:
        return f"{val:,.2f}"
    if val >= 1.0:
        return f"{val:.3f}"
    return f"{val:.4f}"


def fmt_ratio(ratio: Optional[float]) -> str:
    if ratio is None:
        return "n/a"
    return f"{ratio:.3f}x"


def durable_pg_disclosure(settings: Dict[str, str]) -> Optional[str]:
    """Return a non-apples-to-apples disclosure if PG lacks full durability settings."""
    fsync = str(settings.get("fsync", "unknown")).strip().lower()
    sync = str(settings.get("synchronous_commit", "unknown")).strip().lower()
    fpw = str(settings.get("full_page_writes", "unknown")).strip().lower()
    if fsync != "on" or sync != "on":
        return f"NOT apples-to-apples (fsync={fsync}, synchronous_commit={sync}, full_page_writes={fpw})"
    return None


def summarize_results(
    pgarbor_samples: Dict[str, List[float]],
    pg_samples: Dict[str, List[float]],
    pgarbor_notes: Optional[Dict[str, str]] = None,
    pg_notes: Optional[Dict[str, str]] = None,
    specs: Optional[Sequence[BenchSpec]] = None,
) -> List[Dict[str, Any]]:
    pgarbor_notes = pgarbor_notes or {}
    pg_notes = pg_notes or {}
    active_specs = BENCH_SPECS if specs is None else specs
    rows: List[Dict[str, Any]] = []
    for spec in active_specs:
        pa_raw = pgarbor_samples.get(spec.name, [])
        pg_raw = pg_samples.get(spec.name, [])
        pa_med = compute_median(pa_raw)
        pg_med = None if spec.pgarbor_only else compute_median(pg_raw)
        ratio = None if spec.pgarbor_only else compute_ratio(pa_med, pg_med)
        note_parts: List[str] = []
        if spec.name in pgarbor_notes:
            note_parts.append(f"pgarbor: {pgarbor_notes[spec.name]}")
        if spec.name in pg_notes:
            note_parts.append(f"pg: {pg_notes[spec.name]}")
        if not note_parts:
            note_parts.append(interpret_ratio(spec, ratio))
        rows.append(
            {
                "name": spec.name,
                "unit": spec.unit,
                "higher_is_better": spec.higher_is_better,
                "description": spec.description,
                "pgarbor_only": spec.pgarbor_only,
                "pgarbor_samples": pa_raw,
                "pg_samples": pg_raw,
                "pgarbor_median": pa_med,
                "pg_median": pg_med,
                "ratio_pgarbor_over_pg": ratio,
                "note": "; ".join(note_parts),
            }
        )
    return rows


def format_table(rows: Sequence[Dict[str, Any]]) -> str:
    headers = ("Benchmark", "Unit", "PGArbor (med)", "PG 18.7 (med)", "PGArbor/PG", "Note")
    body: List[Tuple[str, ...]] = []
    for r in rows:
        body.append(
            (
                r["name"],
                r["unit"],
                fmt_value(r["pgarbor_median"], r["unit"]),
                fmt_value(r["pg_median"], r["unit"]),
                fmt_ratio(r["ratio_pgarbor_over_pg"]),
                r["note"],
            )
        )
    widths = [len(h) for h in headers]
    for line in body:
        for i, cell in enumerate(line):
            widths[i] = max(widths[i], len(cell))

    def render_row(cells: Sequence[str], right_cols: Tuple[int, ...] = (2, 3, 4)) -> str:
        parts = []
        for i, cell in enumerate(cells):
            if i in right_cols:
                parts.append(cell.rjust(widths[i]))
            else:
                parts.append(cell.ljust(widths[i]))
        return " | ".join(parts)

    sep = "-+-".join("-" * w for w in widths)
    lines = [render_row(headers, ()), sep]
    for line in body:
        lines.append(render_row(line))
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Hardware / environment metadata (RFC 001 §12)
# ---------------------------------------------------------------------------

def _run_text(cmd: Sequence[str]) -> Optional[str]:
    try:
        out = subprocess.check_output(cmd, stderr=subprocess.DEVNULL, text=True, timeout=3)
        val = out.strip()
        return val or None
    except Exception:
        return None


def collect_hardware_info() -> Dict[str, Any]:
    cpu_model: Optional[str] = None
    physical_cores: Optional[int] = None
    logical_cores: Optional[int] = os.cpu_count()
    ram_bytes: Optional[int] = None

    system = platform.system()
    if system == "Darwin":
        cpu_model = _run_text(["sysctl", "-n", "machdep.cpu.brand_string"])
        phys = _run_text(["sysctl", "-n", "hw.physicalcpu"])
        if phys and phys.isdigit():
            physical_cores = int(phys)
        mem = _run_text(["sysctl", "-n", "hw.memsize"])
        if mem and mem.isdigit():
            ram_bytes = int(mem)
    elif system == "Linux":
        try:
            with open("/proc/cpuinfo", "r", encoding="utf-8", errors="ignore") as fh:
                for line in fh:
                    if line.startswith("model name"):
                        cpu_model = line.split(":", 1)[1].strip()
                        break
        except OSError:
            pass
        try:
            with open("/proc/meminfo", "r", encoding="utf-8", errors="ignore") as fh:
                for line in fh:
                    if line.startswith("MemTotal:"):
                        kb = int(line.split()[1])
                        ram_bytes = kb * 1024
                        break
        except (OSError, ValueError, IndexError):
            pass

    if not cpu_model:
        cpu_model = platform.processor() or platform.machine() or "unknown"

    ram_gib = round(ram_bytes / (1024 ** 3), 2) if ram_bytes is not None else None
    return {
        "cpu_model": cpu_model,
        "physical_cores": physical_cores,
        "logical_cores": logical_cores,
        "ram_bytes": ram_bytes,
        "ram_gib": ram_gib,
        "os": platform.platform(),
        "machine": platform.machine(),
        "python_version": platform.python_version(),
    }


def format_metadata(meta: Dict[str, Any]) -> str:
    hw = meta["hardware"]
    cores = (
        f"{hw['physical_cores']}p/{hw['logical_cores']}l"
        if hw.get("physical_cores") is not None
        else f"{hw.get('logical_cores')}l"
    )
    ram = f"{hw['ram_gib']} GiB" if hw.get("ram_gib") is not None else "unknown"
    lines = [
        f"Timestamp (UTC): {meta['timestamp_utc']}",
        f"Hardware:        {hw['cpu_model']} ({cores} cores, {ram} RAM)",
        f"OS / Arch:       {hw['os']} ({hw['machine']})",
        f"Python / Driver: Python {hw['python_version']}, psycopg {meta.get('psycopg_version', 'n/a')}",
        f"Runs per bench:  {meta['runs']} (median reported; ms lower is better, qps/tps higher is better)",
    ]
    for label in ("pgarbor", "pgarbor_durable", "postgres"):
        info = meta.get("servers", {}).get(label)
        if not info:
            continue
        settings = info.get("settings", {})
        s_str = ", ".join(f"{k}={v}" for k, v in settings.items()) or "unavailable"
        lines.append(f"Server [{label}]: version={info.get('server_version', 'unknown')} | {s_str}")
    if "pgarbor_durable" in meta.get("servers", {}) and "postgres" in meta.get("servers", {}):
        pg_disc = durable_pg_disclosure(meta["servers"]["postgres"].get("settings", {}))
        if pg_disc:
            lines.append(f"Durable note:    postgres is {pg_disc}")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Helpers for deterministic test data & server lifecycle
# ---------------------------------------------------------------------------

def _pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _gen_unit_vectors(count: int, dim: int, seed: int = 42) -> List[str]:
    rng = random.Random(seed)
    out: List[str] = []
    for _ in range(count):
        vals = [rng.gauss(0.0, 1.0) for _ in range(dim)]
        norm = math.sqrt(sum(v * v for v in vals)) or 1.0
        out.append("[" + ",".join(f"{v / norm:.6f}" for v in vals) + "]")
    return out


def _bulk_values_sql(table: str, cols: str, start: int, count: int, with_id: bool) -> str:
    if with_id:
        vals = ",".join(f"({i},'v{i}')" for i in range(start, start + count))
    else:
        vals = ",".join(f"('s{i}')" for i in range(start, start + count))
    return f"INSERT INTO {table} ({cols}) VALUES {vals}"


def _wait_ready(psycopg_mod: Any, dsn: str, timeout_s: float = 15.0) -> None:
    deadline = time.perf_counter() + timeout_s
    last_err: Optional[Exception] = None
    while time.perf_counter() < deadline:
        try:
            with psycopg_mod.connect(dsn, autocommit=True, connect_timeout=2) as conn:
                conn.execute("SELECT 1").fetchone()
            return
        except Exception as exc:
            last_err = exc
            time.sleep(0.01)
    raise RuntimeError(f"server at {dsn} did not become ready in {timeout_s}s: {last_err}")


def resolve_pgarbor_fsync(choice: str, pg_fsync: Optional[str]) -> str:
    """Resolve --pgarbor-fsync ('auto', 'on', 'off') to 'on' or 'off'."""
    if choice in ("on", "off"):
        return choice
    if pg_fsync is not None:
        normalized = pg_fsync.strip().lower()
        if normalized in ("on", "off"):
            return normalized
    return "on"


def _point_lookup_worker_init(barrier: Any) -> None:
    global _WORKER_BARRIER
    _WORKER_BARRIER = barrier


_WORKER_BARRIER: Any = None


def _point_lookup_worker(params: Tuple[str, int, int, float, str, bool]) -> Tuple[int, float]:
    """Top-level picklable worker for point_lookup_8c_prepared."""
    dsn, wid, run_idx, point_duration, q_sql, use_global_barrier = params
    import psycopg as worker_psycopg

    wrng = random.Random(1000 + run_idx * 31 + wid)
    with worker_psycopg.connect(dsn, autocommit=True, connect_timeout=10) as wconn:
        with wconn.cursor() as wcur:
            wcur.execute(q_sql, (1,), prepare=True).fetchone()
            if use_global_barrier and _WORKER_BARRIER is not None:
                _WORKER_BARRIER.wait(timeout=15)
            local_c = 0
            start_t = time.perf_counter()
            end_t = start_t + point_duration
            while time.perf_counter() < end_t:
                wcur.execute(q_sql, (wrng.randint(1, 100_000),), prepare=True).fetchone()
                local_c += 1
            elapsed = time.perf_counter() - start_t
            return local_c, elapsed


def _durable_commit_worker(params: Tuple[str, int, int, float, str, bool]) -> Tuple[int, float]:
    """Top-level picklable worker for durable single-row INSERT commit TPS."""
    dsn, wid, run_idx, duration, insert_sql, use_global_barrier = params
    import psycopg as worker_psycopg

    base_id = (wid + 1) * 1_000_000_000 + run_idx * 10_000_000
    with worker_psycopg.connect(dsn, autocommit=True, connect_timeout=10) as wconn:
        with wconn.cursor() as wcur:
            wcur.execute(insert_sql, (base_id,), prepare=True)
            if use_global_barrier and _WORKER_BARRIER is not None:
                _WORKER_BARRIER.wait(timeout=15)
            local_c = 0
            seq = 1
            start_t = time.perf_counter()
            end_t = start_t + duration
            while time.perf_counter() < end_t:
                wcur.execute(insert_sql, (base_id + seq,), prepare=True)
                local_c += 1
                seq += 1
            elapsed = time.perf_counter() - start_t
            return local_c, elapsed


def _start_pgarbor(
    pgarbor_bin: str,
    db_path: str,
    port: int,
    sync_mode: str,
    fsync_mode: str = "on",
) -> subprocess.Popen[bytes]:
    cmd = [
        pgarbor_bin,
        "serve",
        db_path,
        "--host",
        "127.0.0.1",
        "--port",
        str(port),
        "--auth",
        "trust",
        "-c",
        f"synchronous_commit={sync_mode}",
        "-c",
        f"fsync={fsync_mode}",
    ]
    return subprocess.Popen(
        cmd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )


def _stop_proc(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def _query_server_info(psycopg_mod: Any, dsn: str) -> Dict[str, Any]:
    info: Dict[str, Any] = {"server_version": "unknown", "settings": {}}
    with psycopg_mod.connect(dsn, autocommit=True, connect_timeout=5) as conn:
        for key in ("server_version", "fsync", "synchronous_commit", "full_page_writes"):
            try:
                row = conn.execute(f"SHOW {key}").fetchone()
                val = str(row[0]) if row else "unknown"
            except Exception:
                val = "unavailable"
            if key == "server_version":
                info["server_version"] = val
            else:
                info["settings"][key] = val
    return info


# ---------------------------------------------------------------------------
# Benchmark suite runner
# ---------------------------------------------------------------------------

def _populate_int_table(conn: Any, table: str, cols_ddl: str, rows: int, row_fn: Callable[[int], str], chunk: int = 10_000) -> None:
    conn.execute(f"DROP TABLE IF EXISTS {table}")
    conn.execute(f"CREATE TABLE {table} ({cols_ddl})")
    for start in range(1, rows + 1, chunk):
        end = min(start + chunk, rows + 1)
        vals = ",".join(row_fn(i) for i in range(start, end))
        conn.execute(f"INSERT INTO {table} VALUES {vals}")


def run_suite_on_target(
    psycopg_mod: Any,
    label: str,
    dsn: str,
    runs: int,
    point_duration: float,
    selected: set[str],
    is_pgarbor: bool,
    pgarbor_bin: Optional[str] = None,
    sync_mode: str = "off",
    fsync_mode: str = "on",
    workers_mode: str = "processes",
) -> Tuple[Dict[str, List[float]], Dict[str, str]]:
    samples: Dict[str, List[float]] = {s.name: [] for s in BENCH_SPECS}
    notes: Dict[str, str] = {}

    def want(name: str) -> bool:
        return name in selected

    # 1. init_and_ready (PGArbor-only)
    if is_pgarbor and pgarbor_bin and want("init_and_ready"):
        for r in range(runs):
            with tempfile.TemporaryDirectory(prefix="pgarbor-bench-init-") as td:
                db_file = os.path.join(td, "init.pga")
                port = _pick_free_port()
                init_dsn = f"postgresql://postgres@127.0.0.1:{port}/postgres"
                t0 = time.perf_counter()
                subprocess.check_call(
                    [pgarbor_bin, "init", db_file],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                proc = _start_pgarbor(pgarbor_bin, db_file, port, sync_mode, fsync_mode)
                try:
                    _wait_ready(psycopg_mod, init_dsn, timeout_s=20.0)
                    elapsed_ms = (time.perf_counter() - t0) * 1000.0
                    samples["init_and_ready"].append(elapsed_ms)
                finally:
                    _stop_proc(proc)
        print(f"  [{label}] init_and_ready: {fmt_value(compute_median(samples['init_and_ready']), 'ms')} ms", flush=True)

    with psycopg_mod.connect(dsn, autocommit=True, connect_timeout=10) as conn:
        # 2. bulk_insert_50k_multi_val
        if want("bulk_insert_50k_multi_val"):
            sql_bulk = _bulk_values_sql("b_bulk", "id, val", 1, 50_000, with_id=True)
            for _ in range(runs):
                conn.execute("DROP TABLE IF EXISTS b_bulk")
                conn.execute("CREATE TABLE b_bulk (id int, val text)")
                t0 = time.perf_counter()
                conn.execute(sql_bulk)
                samples["bulk_insert_50k_multi_val"].append((time.perf_counter() - t0) * 1000.0)
            conn.execute("DROP TABLE IF EXISTS b_bulk")
            print(f"  [{label}] bulk_insert_50k_multi_val: {fmt_value(compute_median(samples['bulk_insert_50k_multi_val']), 'ms')} ms", flush=True)

        # 3. serial_insert_5k_multi_val
        if want("serial_insert_5k_multi_val"):
            sql_ser = _bulk_values_sql("b_ser", "val", 1, 5_000, with_id=False)
            for _ in range(runs):
                conn.execute("DROP TABLE IF EXISTS b_ser")
                conn.execute("CREATE TABLE b_ser (id serial, val text)")
                t0 = time.perf_counter()
                conn.execute(sql_ser)
                samples["serial_insert_5k_multi_val"].append((time.perf_counter() - t0) * 1000.0)
            conn.execute("DROP TABLE IF EXISTS b_ser")
            print(f"  [{label}] serial_insert_5k_multi_val: {fmt_value(compute_median(samples['serial_insert_5k_multi_val']), 'ms')} ms", flush=True)

        # 4. delete_200k
        if want("delete_200k"):
            for _ in range(runs):
                _populate_int_table(conn, "b_del", "id int", 200_000, lambda i: f"({i})", chunk=25_000)
                t0 = time.perf_counter()
                conn.execute("DELETE FROM b_del")
                samples["delete_200k"].append((time.perf_counter() - t0) * 1000.0)
            conn.execute("DROP TABLE IF EXISTS b_del")
            print(f"  [{label}] delete_200k: {fmt_value(compute_median(samples['delete_200k']), 'ms')} ms", flush=True)

        # 5. add_pk_100k (also seeds b_pk if needed by downstream benchmarks)
        need_b_pk = any(
            want(n)
            for n in (
                "add_pk_100k",
                "order_desc_limit1",
                "max_id",
                "agg_100k",
                "point_lookup_1c_prepared",
                "point_lookup_1c_simple",
                "point_lookup_8c_prepared",
            )
        )
        if want("add_pk_100k"):
            for _ in range(runs):
                _populate_int_table(conn, "b_pk", "id int, val int", 100_000, lambda i: f"({i},{i * 3})", chunk=20_000)
                t0 = time.perf_counter()
                conn.execute("ALTER TABLE b_pk ADD PRIMARY KEY (id)")
                samples["add_pk_100k"].append((time.perf_counter() - t0) * 1000.0)
            print(f"  [{label}] add_pk_100k: {fmt_value(compute_median(samples['add_pk_100k']), 'ms')} ms", flush=True)
        elif need_b_pk:
            _populate_int_table(conn, "b_pk", "id int, val int", 100_000, lambda i: f"({i},{i * 3})", chunk=20_000)
            conn.execute("ALTER TABLE b_pk ADD PRIMARY KEY (id)")

        if need_b_pk:
            try:
                conn.execute("ANALYZE b_pk")
            except Exception:
                pass

        # 6. order_desc_limit1
        if want("order_desc_limit1"):
            iters = 100
            conn.execute("SELECT id FROM b_pk ORDER BY id DESC LIMIT 1").fetchone()
            for _ in range(runs):
                t0 = time.perf_counter()
                for _i in range(iters):
                    conn.execute("SELECT id FROM b_pk ORDER BY id DESC LIMIT 1").fetchone()
                samples["order_desc_limit1"].append(((time.perf_counter() - t0) * 1000.0) / iters)
            print(f"  [{label}] order_desc_limit1: {fmt_value(compute_median(samples['order_desc_limit1']), 'ms')} ms", flush=True)

        # 7. max_id
        if want("max_id"):
            iters = 100
            conn.execute("SELECT max(id) FROM b_pk").fetchone()
            for _ in range(runs):
                t0 = time.perf_counter()
                for _i in range(iters):
                    conn.execute("SELECT max(id) FROM b_pk").fetchone()
                samples["max_id"].append(((time.perf_counter() - t0) * 1000.0) / iters)
            print(f"  [{label}] max_id: {fmt_value(compute_median(samples['max_id']), 'ms')} ms", flush=True)

        # 8. agg_100k
        if want("agg_100k"):
            iters = 10
            conn.execute("SELECT count(*), sum(id) FROM b_pk").fetchone()
            for _ in range(runs):
                t0 = time.perf_counter()
                for _i in range(iters):
                    conn.execute("SELECT count(*), sum(id) FROM b_pk").fetchone()
                samples["agg_100k"].append(((time.perf_counter() - t0) * 1000.0) / iters)
            print(f"  [{label}] agg_100k: {fmt_value(compute_median(samples['agg_100k']), 'ms')} ms", flush=True)

        # 9. hash_join_agg_20kx40k
        if want("hash_join_agg_20kx40k"):
            _populate_int_table(
                conn, "b_j1", "id int, k int, v int", 20_000,
                lambda i: f"({i},{i % 10000},{i % 100})", chunk=10_000,
            )
            _populate_int_table(
                conn, "b_j2", "id int, k int, v int", 40_000,
                lambda i: f"({i},{i % 10000},{i % 100})", chunk=10_000,
            )
            join_sql = "SELECT count(*), sum(a.v + b.v) FROM b_j1 a JOIN b_j2 b ON a.k = b.k"
            conn.execute(join_sql).fetchone()
            iters = 3
            for _ in range(runs):
                t0 = time.perf_counter()
                for _i in range(iters):
                    conn.execute(join_sql).fetchone()
                samples["hash_join_agg_20kx40k"].append(((time.perf_counter() - t0) * 1000.0) / iters)
            conn.execute("DROP TABLE IF EXISTS b_j1")
            conn.execute("DROP TABLE IF EXISTS b_j2")
            print(f"  [{label}] hash_join_agg_20kx40k: {fmt_value(compute_median(samples['hash_join_agg_20kx40k']), 'ms')} ms", flush=True)

        # 10. point_lookup_1c_prepared
        if want("point_lookup_1c_prepared"):
            rng = random.Random(101)
            q_sql = "SELECT id, val FROM b_pk WHERE id = %s"
            with conn.cursor() as cur:
                cur.execute(q_sql, (1,), prepare=True).fetchone()
                for _ in range(runs):
                    count = 0
                    t0 = time.perf_counter()
                    deadline = t0 + point_duration
                    while time.perf_counter() < deadline:
                        cur.execute(q_sql, (rng.randint(1, 100_000),), prepare=True).fetchone()
                        count += 1
                    elapsed = time.perf_counter() - t0
                    samples["point_lookup_1c_prepared"].append(count / max(elapsed, 1e-9))
            print(f"  [{label}] point_lookup_1c_prepared: {fmt_value(compute_median(samples['point_lookup_1c_prepared']), 'qps')} qps", flush=True)

        # 11. point_lookup_1c_simple (strictly simple query protocol via libpq PQexec)
        if want("point_lookup_1c_simple"):
            rng = random.Random(202)
            # warm up
            conn.pgconn.exec_(b"SELECT id, val FROM b_pk WHERE id = 1")
            for _ in range(runs):
                count = 0
                t0 = time.perf_counter()
                deadline = t0 + point_duration
                while time.perf_counter() < deadline:
                    k = rng.randint(1, 100_000)
                    res = conn.pgconn.exec_(f"SELECT id, val FROM b_pk WHERE id = {k}".encode("ascii"))
                    if res.status not in (2, 1):  # PGRES_TUPLES_OK=2, PGRES_COMMAND_OK=1
                        raise RuntimeError(f"simple point lookup failed: {conn.pgconn.error_message!r}")
                    count += 1
                elapsed = time.perf_counter() - t0
                samples["point_lookup_1c_simple"].append(count / max(elapsed, 1e-9))
            print(f"  [{label}] point_lookup_1c_simple: {fmt_value(compute_median(samples['point_lookup_1c_simple']), 'qps')} qps", flush=True)

        # 12. point_lookup_8c_prepared
        if want("point_lookup_8c_prepared"):
            n_workers = 8
            q_sql = "SELECT id, val FROM b_pk WHERE id = %s"
            for r in range(runs):
                if workers_mode == "processes":
                    mp_ctx = multiprocessing.get_context("spawn")
                    barrier = mp_ctx.Barrier(n_workers)
                    work_items = [
                        (dsn, wid, r, point_duration, q_sql, True)
                        for wid in range(n_workers)
                    ]
                    with concurrent.futures.ProcessPoolExecutor(
                        max_workers=n_workers,
                        mp_context=mp_ctx,
                        initializer=_point_lookup_worker_init,
                        initargs=(barrier,),
                    ) as pool:
                        results = list(pool.map(_point_lookup_worker, work_items))
                    total = sum(c for c, _elapsed in results)
                    max_elapsed = max((elapsed for _c, elapsed in results), default=point_duration)
                    samples["point_lookup_8c_prepared"].append(total / max(max_elapsed, 1e-9))
                else:
                    barrier = threading.Barrier(n_workers)
                    counts = [0] * n_workers
                    errors: List[Exception] = []

                    def worker(wid: int) -> None:
                        try:
                            wrng = random.Random(1000 + r * 31 + wid)
                            with psycopg_mod.connect(dsn, autocommit=True, connect_timeout=10) as wconn:
                                with wconn.cursor() as wcur:
                                    wcur.execute(q_sql, (1,), prepare=True).fetchone()
                                    barrier.wait(timeout=15)
                                    local_c = 0
                                    end_t = time.perf_counter() + point_duration
                                    while time.perf_counter() < end_t:
                                        wcur.execute(q_sql, (wrng.randint(1, 100_000),), prepare=True).fetchone()
                                        local_c += 1
                                    counts[wid] = local_c
                        except Exception as exc:
                            errors.append(exc)

                    threads = [threading.Thread(target=worker, args=(i,)) for i in range(n_workers)]
                    for t in threads:
                        t.start()
                    for t in threads:
                        t.join()
                    if errors:
                        raise RuntimeError(f"point_lookup_8c_prepared worker error: {errors[0]}")
                    total = sum(counts)
                    samples["point_lookup_8c_prepared"].append(total / max(point_duration, 1e-9))
            print(f"  [{label}] point_lookup_8c_prepared ({workers_mode}): {fmt_value(compute_median(samples['point_lookup_8c_prepared']), 'qps')} qps", flush=True)

        # Cleanup b_pk
        if need_b_pk:
            conn.execute("DROP TABLE IF EXISTS b_pk")

        # 13. pgvector_hnsw_build_and_search
        if want("pgvector_hnsw_build_and_search"):
            ext_ok = False
            try:
                conn.execute("CREATE EXTENSION IF NOT EXISTS vector")
                ext_ok = True
            except Exception as exc:
                notes["pgvector_hnsw_build_and_search"] = f"skipped (vector ext unavailable: {exc.__class__.__name__})"
                print(f"  [{label}] pgvector_hnsw_build_and_search: SKIPPED ({exc.__class__.__name__})", flush=True)
            if ext_ok:
                vecs = _gen_unit_vectors(2_000, 64, seed=42)
                qvecs = _gen_unit_vectors(50, 64, seed=99)
                conn.execute("DROP TABLE IF EXISTS b_vec")
                conn.execute("CREATE TABLE b_vec (id int, emb vector(64))")
                for start in range(0, len(vecs), 500):
                    chunk = vecs[start : start + 500]
                    vals = ",".join(f"({start + idx + 1},'{v}')" for idx, v in enumerate(chunk))
                    conn.execute(f"INSERT INTO b_vec (id, emb) VALUES {vals}")
                for _ in range(runs):
                    conn.execute("DROP INDEX IF EXISTS b_vec_hnsw_idx")
                    t0 = time.perf_counter()
                    conn.execute("CREATE INDEX b_vec_hnsw_idx ON b_vec USING hnsw (emb vector_cosine_ops)")
                    for qv in qvecs:
                        conn.execute(
                            "SELECT id FROM b_vec ORDER BY emb <=> %s::vector LIMIT 10",
                            (qv,),
                        ).fetchall()
                    samples["pgvector_hnsw_build_and_search"].append((time.perf_counter() - t0) * 1000.0)
                conn.execute("DROP TABLE IF EXISTS b_vec")
                print(f"  [{label}] pgvector_hnsw_build_and_search: {fmt_value(compute_median(samples['pgvector_hnsw_build_and_search']), 'ms')} ms", flush=True)

        # 14. branch_create (PGArbor-only)
        if is_pgarbor and want("branch_create"):
            for r in range(runs):
                bname = f"bench_br_{r}"
                t0 = time.perf_counter()
                conn.execute("SELECT pgarbor_create_branch(%s, 'main')", (bname,)).fetchone()
                elapsed_ms = (time.perf_counter() - t0) * 1000.0
                samples["branch_create"].append(elapsed_ms)
                try:
                    conn.execute("SELECT pgarbor_delete_branch(%s)", (bname,)).fetchone()
                except Exception:
                    pass
            print(f"  [{label}] branch_create: {fmt_value(compute_median(samples['branch_create']), 'ms')} ms", flush=True)

    return samples, notes


def run_durable_suite_on_target(
    psycopg_mod: Any,
    label: str,
    dsn: str,
    runs: int,
    duration: float,
    selected: set[str],
    workers_mode: str = "processes",
    server_settings: Optional[Dict[str, str]] = None,
    is_pgarbor: bool = False,
) -> Tuple[Dict[str, List[float]], Dict[str, str]]:
    samples: Dict[str, List[float]] = {s.name: [] for s in DURABLE_BENCH_SPECS}
    notes: Dict[str, str] = {}
    insert_sql = "INSERT INTO b_dur (id, payload) VALUES (%s, 'dur')"

    disclosure = None if is_pgarbor else durable_pg_disclosure(server_settings or {})

    with psycopg_mod.connect(dsn, autocommit=True, connect_timeout=10) as conn:
        if "commit_1c_durable" in selected:
            for r in range(runs):
                conn.execute("DROP TABLE IF EXISTS b_dur")
                conn.execute("CREATE TABLE b_dur (id bigint PRIMARY KEY, payload text)")
                committed, elapsed = _durable_commit_worker((dsn, 0, r, duration, insert_sql, False))
                samples["commit_1c_durable"].append(committed / max(elapsed, 1e-9))
            if disclosure:
                notes["commit_1c_durable"] = disclosure
            print(
                f"  [{label}] commit_1c_durable: {fmt_value(compute_median(samples['commit_1c_durable']), 'tps')} tps",
                flush=True,
            )

        if "commit_8c_durable" in selected:
            n_workers = 8
            for r in range(runs):
                conn.execute("DROP TABLE IF EXISTS b_dur")
                conn.execute("CREATE TABLE b_dur (id bigint PRIMARY KEY, payload text)")
                if workers_mode == "processes":
                    mp_ctx = multiprocessing.get_context("spawn")
                    barrier = mp_ctx.Barrier(n_workers)
                    work_items = [
                        (dsn, wid, r, duration, insert_sql, True)
                        for wid in range(n_workers)
                    ]
                    with concurrent.futures.ProcessPoolExecutor(
                        max_workers=n_workers,
                        mp_context=mp_ctx,
                        initializer=_point_lookup_worker_init,
                        initargs=(barrier,),
                    ) as pool:
                        results = list(pool.map(_durable_commit_worker, work_items))
                    total = sum(c for c, _elapsed in results)
                    max_elapsed = max((elapsed for _c, elapsed in results), default=duration)
                    samples["commit_8c_durable"].append(total / max(max_elapsed, 1e-9))
                else:
                    barrier = threading.Barrier(n_workers)
                    counts = [0] * n_workers
                    elapsed_by_worker = [duration] * n_workers
                    errors: List[Exception] = []

                    def worker(wid: int) -> None:
                        try:
                            base_id = (wid + 1) * 1_000_000_000 + r * 10_000_000
                            with psycopg_mod.connect(dsn, autocommit=True, connect_timeout=10) as wconn:
                                with wconn.cursor() as wcur:
                                    wcur.execute(insert_sql, (base_id,), prepare=True)
                                    barrier.wait(timeout=15)
                                    local_c = 0
                                    seq = 1
                                    start_t = time.perf_counter()
                                    end_t = start_t + duration
                                    while time.perf_counter() < end_t:
                                        wcur.execute(insert_sql, (base_id + seq,), prepare=True)
                                        local_c += 1
                                        seq += 1
                                    elapsed_by_worker[wid] = time.perf_counter() - start_t
                                    counts[wid] = local_c
                        except Exception as exc:
                            errors.append(exc)

                    threads = [threading.Thread(target=worker, args=(i,)) for i in range(n_workers)]
                    for t in threads:
                        t.start()
                    for t in threads:
                        t.join()
                    if errors:
                        raise RuntimeError(f"commit_8c_durable worker error: {errors[0]}")
                    total = sum(counts)
                    max_elapsed = max(elapsed_by_worker, default=duration)
                    samples["commit_8c_durable"].append(total / max(max_elapsed, 1e-9))
            if disclosure:
                notes["commit_8c_durable"] = disclosure
            print(
                f"  [{label}] commit_8c_durable ({workers_mode}): {fmt_value(compute_median(samples['commit_8c_durable']), 'tps')} tps",
                flush=True,
            )

        conn.execute("DROP TABLE IF EXISTS b_dur")

    return samples, notes


# ---------------------------------------------------------------------------
# Self-test (no psycopg or live server required)
# ---------------------------------------------------------------------------

def run_self_test() -> int:
    # 1. Median computation
    assert compute_median([3.0, 1.0, 2.0]) == 2.0
    assert compute_median([10.0, 20.0]) == 15.0
    assert compute_median([5.0, float("nan"), 1.0, 9.0]) == 5.0
    assert compute_median([]) is None

    # 2. Ratio computation
    assert compute_ratio(2.0, 4.0) == 0.5
    assert compute_ratio(10.0, 5.0) == 2.0
    assert compute_ratio(None, 5.0) is None
    assert compute_ratio(5.0, None) is None
    assert compute_ratio(5.0, 0.0) is None
    assert compute_ratio(5.0, -1.0) is None

    # 3. Interpretation notes
    lat_spec = SPEC_BY_NAME["delete_200k"]
    qps_spec = SPEC_BY_NAME["point_lookup_1c_prepared"]
    br_spec = SPEC_BY_NAME["branch_create"]
    assert interpret_ratio(lat_spec, 0.25) == "4.00x faster"
    assert interpret_ratio(lat_spec, 2.0) == "2.00x slower"
    assert interpret_ratio(qps_spec, 1.5) == "1.50x faster"
    assert interpret_ratio(qps_spec, 0.5) == "2.00x slower"
    assert interpret_ratio(br_spec, 1.0) == "PGArbor-only"

    # 4. Formatting & summary payload
    pa = {
        "init_and_ready": [45.0, 42.0, 48.0],
        "delete_200k": [2.5, 2.6, 2.7],
        "point_lookup_1c_prepared": [19000.0, 20000.0, 21000.0],
        "branch_create": [0.4, 0.5, 0.6],
    }
    pg = {
        "delete_200k": [35.0, 36.0, 34.0],
        "point_lookup_1c_prepared": [10000.0, 10500.0, 9500.0],
    }
    rows = summarize_results(pa, pg, pg_notes={"pgvector_hnsw_build_and_search": "skipped (no vector)"})
    assert len(rows) == len(BENCH_SPECS) == 14
    by_name = {r["name"]: r for r in rows}
    assert by_name["delete_200k"]["pgarbor_median"] == 2.6
    assert by_name["delete_200k"]["pg_median"] == 35.0
    assert abs(by_name["delete_200k"]["ratio_pgarbor_over_pg"] - (2.6 / 35.0)) < 1e-9
    assert by_name["point_lookup_1c_prepared"]["ratio_pgarbor_over_pg"] == 2.0
    assert by_name["init_and_ready"]["pg_median"] is None
    assert by_name["branch_create"]["ratio_pgarbor_over_pg"] is None

    table = format_table(rows)
    assert "Benchmark" in table
    assert "PGArbor/PG" in table
    assert "delete_200k" in table
    assert "pgvector_hnsw_build_and_search" in table
    assert "skipped (no vector)" in table

    # 5. Deterministic vector generator + bulk SQL helper
    vecs = _gen_unit_vectors(4, 8, seed=7)
    assert len(vecs) == 4 and vecs[0].startswith("[") and vecs[0].endswith("]")
    vals = [float(x) for x in vecs[0][1:-1].split(",")]
    norm = math.sqrt(sum(x * x for x in vals))
    assert abs(norm - 1.0) < 1e-4
    assert _bulk_values_sql("t", "id, val", 1, 2, True) == "INSERT INTO t (id, val) VALUES (1,'v1'),(2,'v2')"
    assert _bulk_values_sql("t", "val", 1, 2, False) == "INSERT INTO t (val) VALUES ('s1'),('s2')"

    # 6. Metadata & JSON round-trip
    meta = {
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "hardware": collect_hardware_info(),
        "psycopg_version": "self-test",
        "runs": 3,
        "servers": {
            "pgarbor": {"server_version": "18.7", "settings": {"fsync": "off", "synchronous_commit": "off"}},
            "postgres": {"server_version": "18.7", "settings": {"fsync": "off", "synchronous_commit": "off"}},
        },
        "benchmarks": rows,
    }
    rendered_meta = format_metadata(meta)
    assert "fsync=off" in rendered_meta and "synchronous_commit=off" in rendered_meta
    encoded = json.dumps(meta)
    decoded = json.loads(encoded)
    assert len(decoded["benchmarks"]) == 14

    # 7. --pgarbor-fsync resolution & picklable worker
    assert resolve_pgarbor_fsync("auto", "off") == "off"
    assert resolve_pgarbor_fsync("auto", "on") == "on"
    assert resolve_pgarbor_fsync("auto", "OFF") == "off"
    assert resolve_pgarbor_fsync("auto", None) == "on"
    assert resolve_pgarbor_fsync("auto", "unavailable") == "on"
    assert resolve_pgarbor_fsync("on", "off") == "on"
    assert resolve_pgarbor_fsync("off", "on") == "off"
    assert pickle.loads(pickle.dumps(_point_lookup_worker)) is _point_lookup_worker
    assert pickle.loads(pickle.dumps(_durable_commit_worker)) is _durable_commit_worker

    # 8. Durable specs, tps formatting, ratio math, disclosure & CLI parsing
    assert len(BENCH_SPECS) == 14
    assert len(DURABLE_BENCH_SPECS) == 2
    assert [s.name for s in DURABLE_BENCH_SPECS] == ["commit_1c_durable", "commit_8c_durable"]
    assert all(s.unit == "tps" and s.higher_is_better for s in DURABLE_BENCH_SPECS)
    assert fmt_value(246.7, "tps") == "246.7"
    assert fmt_value(1776.7, "tps") == "1,776.7"
    assert fmt_value(None, "tps") == "n/a"
    assert interpret_ratio(DURABLE_BENCH_SPECS[0], 2.0) == "2.00x faster"
    assert interpret_ratio(DURABLE_BENCH_SPECS[1], 0.5) == "2.00x slower"
    assert durable_pg_disclosure({"fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"}) is None
    off_disc = durable_pg_disclosure({"fsync": "off", "synchronous_commit": "off", "full_page_writes": "off"})
    assert off_disc is not None and "NOT apples-to-apples" in off_disc and "fsync=off" in off_disc
    dur_rows = summarize_results(
        {"commit_1c_durable": [240.0, 246.7, 250.0], "commit_8c_durable": [1750.0, 1776.7, 1800.0]},
        {"commit_1c_durable": [200.0, 200.0, 200.0], "commit_8c_durable": [1000.0, 1000.0, 1000.0]},
        specs=list(BENCH_SPECS) + list(DURABLE_BENCH_SPECS),
    )
    assert len(dur_rows) == 16
    dur_by_name = {r["name"]: r for r in dur_rows}
    assert abs(dur_by_name["commit_1c_durable"]["ratio_pgarbor_over_pg"] - (246.7 / 200.0)) < 1e-9
    assert abs(dur_by_name["commit_8c_durable"]["ratio_pgarbor_over_pg"] - (1776.7 / 1000.0)) < 1e-9
    dur_meta = dict(meta)
    dur_meta["servers"] = {
        "pgarbor_durable": {
            "server_version": "18.7",
            "settings": {"fsync": "on", "synchronous_commit": "on", "full_page_writes": "on"},
        },
        "postgres": {
            "server_version": "18.7",
            "settings": {"fsync": "off", "synchronous_commit": "off", "full_page_writes": "off"},
        },
    }
    rendered_dur_meta = format_metadata(dur_meta)
    assert "Server [pgarbor_durable]" in rendered_dur_meta and "fsync=on" in rendered_dur_meta
    assert "NOT apples-to-apples" in rendered_dur_meta

    parser = build_parser()
    parsed_default = parser.parse_args(["--self-test"])
    assert parsed_default.pgarbor_fsync == "auto"
    assert parsed_default.workers_mode == "processes"
    assert parsed_default.durable is False
    parsed_custom = parser.parse_args(["--pgarbor-fsync", "off", "--workers-mode", "threads", "--durable", "--self-test"])
    assert parsed_custom.pgarbor_fsync == "off"
    assert parsed_custom.workers_mode == "threads"
    assert parsed_custom.durable is True

    print("bench_vs_pg.py --self-test: PASS (14 default + 2 durable specs, stats, ratio, table, metadata, JSON, fsync/workers/durable verified)")
    return 0


# ---------------------------------------------------------------------------
# CLI entrypoint
# ---------------------------------------------------------------------------

def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Reproducible head-to-head benchmark suite: PGArbor vs PostgreSQL 18.7"
    )
    parser.add_argument("--pgarbor-bin", help="Path to pgarbor binary to benchmark")
    parser.add_argument("--pg-dsn", help="PostgreSQL 18.7 DSN (e.g. postgresql://postgres:postgres@127.0.0.1:54321/postgres)")
    parser.add_argument("--runs", type=int, default=3, help="Number of timed runs per benchmark (default: 3)")
    parser.add_argument("--point-duration", type=float, default=1.0, help="Seconds per point-lookup run (default: 1.0)")
    parser.add_argument("--pgarbor-sync", choices=("off", "on"), default="off", help="PGArbor synchronous_commit setting (default: off)")
    parser.add_argument(
        "--pgarbor-fsync",
        choices=("auto", "on", "off"),
        default="auto",
        help="PGArbor fsync setting (default: auto matches --pg-dsn SHOW fsync, else on)",
    )
    parser.add_argument(
        "--workers-mode",
        choices=("threads", "processes"),
        default="processes",
        help="Concurrency driver for point_lookup_8c_prepared (default: processes)",
    )
    parser.add_argument(
        "--durable",
        action="store_true",
        default=False,
        help="Also run durable group-commit TPS benchmarks (fsync=on, synchronous_commit=on)",
    )
    parser.add_argument("--only", help="Comma-separated subset of benchmark names to run")
    parser.add_argument("--json", dest="json_path", help="Optional path to write full JSON results")
    parser.add_argument("--self-test", action="store_true", help="Validate stats/formatting/ratio math without a live server")
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    if not args.pgarbor_bin and not args.pg_dsn:
        parser.error("provide at least one of --pgarbor-bin or --pg-dsn (or use --self-test)")
    if args.runs < 1:
        parser.error("--runs must be >= 1")

    try:
        import psycopg
    except ImportError as exc:
        print(
            f"error: psycopg (v3) is required for live benchmarks "
            f"(try: uv run --no-project --with 'psycopg[binary]' python3 {sys.argv[0]} ...): {exc}",
            file=sys.stderr,
        )
        return 2

    active_specs: List[BenchSpec] = list(BENCH_SPECS)
    if args.durable:
        active_specs.extend(DURABLE_BENCH_SPECS)
    active_by_name: Dict[str, BenchSpec] = {s.name: s for s in active_specs}
    durable_names = {s.name for s in DURABLE_BENCH_SPECS}

    if args.only:
        selected = {item.strip() for item in args.only.split(",") if item.strip()}
        unknown = sorted(selected - set(active_by_name))
        if unknown:
            parser.error(f"unknown benchmark(s): {', '.join(unknown)}")
    else:
        selected = set(active_by_name)

    selected_default = selected & set(SPEC_BY_NAME)
    selected_durable = selected & durable_names

    meta: Dict[str, Any] = {
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "hardware": collect_hardware_info(),
        "psycopg_version": psycopg.__version__,
        "runs": args.runs,
        "point_duration_s": args.point_duration,
        "servers": {},
    }

    pg_info: Optional[Dict[str, Any]] = None
    if args.pg_dsn:
        pg_info = _query_server_info(psycopg, args.pg_dsn)
        meta["servers"]["postgres"] = pg_info
    pgarbor_fsync = resolve_pgarbor_fsync(
        args.pgarbor_fsync,
        pg_info.get("settings", {}).get("fsync") if pg_info else None,
    )
    meta["pgarbor_fsync_requested"] = args.pgarbor_fsync
    meta["pgarbor_fsync_effective"] = pgarbor_fsync
    meta["workers_mode"] = args.workers_mode
    if args.durable:
        meta["durable_enabled"] = True

    pa_samples: Dict[str, List[float]] = {}
    pa_notes: Dict[str, str] = {}
    pg_samples: Dict[str, List[float]] = {}
    pg_notes: Dict[str, str] = {}

    if args.pgarbor_bin and selected_default:
        print(f"Running PGArbor suite ({args.pgarbor_bin}, fsync={pgarbor_fsync}, sync={args.pgarbor_sync}, workers={args.workers_mode})...", flush=True)
        with tempfile.TemporaryDirectory(prefix="pgarbor-bench-run-") as td:
            db_file = os.path.join(td, "bench.pga")
            port = _pick_free_port()
            pa_dsn = f"postgresql://postgres@127.0.0.1:{port}/postgres"
            subprocess.check_call(
                [args.pgarbor_bin, "init", db_file],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            proc = _start_pgarbor(args.pgarbor_bin, db_file, port, args.pgarbor_sync, pgarbor_fsync)
            try:
                _wait_ready(psycopg, pa_dsn, timeout_s=20.0)
                meta["servers"]["pgarbor"] = _query_server_info(psycopg, pa_dsn)
                pa_samples, pa_notes = run_suite_on_target(
                    psycopg,
                    "pgarbor",
                    pa_dsn,
                    args.runs,
                    args.point_duration,
                    selected_default,
                    is_pgarbor=True,
                    pgarbor_bin=args.pgarbor_bin,
                    sync_mode=args.pgarbor_sync,
                    fsync_mode=pgarbor_fsync,
                    workers_mode=args.workers_mode,
                )
            finally:
                _stop_proc(proc)

    if args.pgarbor_bin and selected_durable:
        print(f"Running PGArbor durable suite ({args.pgarbor_bin}, fsync=on, sync=on, workers={args.workers_mode})...", flush=True)
        with tempfile.TemporaryDirectory(prefix="pgarbor-bench-durable-") as td:
            db_file = os.path.join(td, "durable.pga")
            port = _pick_free_port()
            dur_dsn = f"postgresql://postgres@127.0.0.1:{port}/postgres"
            subprocess.check_call(
                [args.pgarbor_bin, "init", db_file],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            proc = _start_pgarbor(args.pgarbor_bin, db_file, port, sync_mode="on", fsync_mode="on")
            try:
                _wait_ready(psycopg, dur_dsn, timeout_s=20.0)
                dur_info = _query_server_info(psycopg, dur_dsn)
                meta["servers"]["pgarbor_durable"] = dur_info
                dur_samples, dur_notes = run_durable_suite_on_target(
                    psycopg,
                    "pgarbor_durable",
                    dur_dsn,
                    args.runs,
                    args.point_duration,
                    selected_durable,
                    workers_mode=args.workers_mode,
                    server_settings=dur_info.get("settings", {}),
                    is_pgarbor=True,
                )
                pa_samples.update(dur_samples)
                pa_notes.update(dur_notes)
            finally:
                _stop_proc(proc)

    if args.pg_dsn and selected_default:
        print(f"Running PostgreSQL 18.7 suite (workers={args.workers_mode})...", flush=True)
        pg_samples, pg_notes = run_suite_on_target(
            psycopg,
            "postgres",
            args.pg_dsn,
            args.runs,
            args.point_duration,
            selected_default,
            is_pgarbor=False,
            workers_mode=args.workers_mode,
        )

    if args.pg_dsn and selected_durable:
        pg_settings = pg_info.get("settings", {}) if pg_info else {}
        print(
            f"Running PostgreSQL 18.7 durable suite (workers={args.workers_mode}, "
            f"fsync={pg_settings.get('fsync', 'unknown')}, "
            f"synchronous_commit={pg_settings.get('synchronous_commit', 'unknown')}, "
            f"full_page_writes={pg_settings.get('full_page_writes', 'unknown')})...",
            flush=True,
        )
        pg_dur_samples, pg_dur_notes = run_durable_suite_on_target(
            psycopg,
            "postgres",
            args.pg_dsn,
            args.runs,
            args.point_duration,
            selected_durable,
            workers_mode=args.workers_mode,
            server_settings=pg_settings,
            is_pgarbor=False,
        )
        pg_samples.update(pg_dur_samples)
        pg_notes.update(pg_dur_notes)

    rows = [
        r for r in summarize_results(pa_samples, pg_samples, pa_notes, pg_notes, specs=active_specs)
        if r["name"] in selected
    ]
    meta["benchmarks"] = rows

    print()
    print(format_metadata(meta))
    print()
    print(format_table(rows))

    if args.json_path:
        with open(args.json_path, "w", encoding="utf-8") as fh:
            json.dump(meta, fh, indent=2)
            fh.write("\n")
        print(f"\nWrote JSON results to {args.json_path}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
