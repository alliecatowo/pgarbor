#!/usr/bin/env python3
"""Scale benchmark for PGArbor pgvector HNSW build time, KNN latency, and recall@10.

Targets 10k and 100k rows of vector(128) and vector(384), reporting:
  - Bulk load time (ms)
  - HNSW index build time (ms) and throughput (vec/s)
  - KNN search latency P50 / P95 / P99 (ms) and QPS
  - Mean recall@k against exact brute-force ground truth

Usage:
    # Self-test (stdlib-only, no psycopg or server required):
    python3 scripts/bench_vector_scale.py --self-test

    # Live run against a running PGArbor or PostgreSQL endpoint:
    uv run --no-project --with 'psycopg[binary]' python3 scripts/bench_vector_scale.py \\
        --dsn postgresql://postgres:postgres@127.0.0.1:5432/postgres \\
        --scales 10k,100k --dims 128,384 --queries 100 --metric cosine \\
        --json vector-scale-results.json

    # Live run launching a temporary PGArbor server binary:
    uv run --no-project --with 'psycopg[binary]' python3 scripts/bench_vector_scale.py \\
        --pgarbor-bin target/release/pgarbor \\
        --scales 10k,100k --dims 128,384 --queries 100
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import json
import math
import os
import platform
import random
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple


# ---------------------------------------------------------------------------
# Pure-stdlib vector math, ground-truth KNN, and statistics helpers
# ---------------------------------------------------------------------------

METRIC_INFO: Dict[str, Tuple[str, str]] = {
    "l2": ("vector_l2_ops", "<->"),
    "cosine": ("vector_cosine_ops", "<=>"),
    "ip": ("vector_ip_ops", "<#>"),
}

DEFAULT_SCALES: Tuple[int, ...] = (10_000, 100_000)
DEFAULT_DIMS: Tuple[int, ...] = (128, 384)


def parse_scales(spec: str) -> List[int]:
    """Parse comma-separated row counts with optional k/m suffix (e.g. '10k,100k')."""
    out: List[int] = []
    for raw in spec.split(","):
        tok = raw.strip().lower().replace("_", "")
        if not tok:
            continue
        mult = 1
        if tok.endswith("k"):
            mult = 1_000
            tok = tok[:-1]
        elif tok.endswith("m"):
            mult = 1_000_000
            tok = tok[:-1]
        val = int(tok) * mult
        if val < 1:
            raise ValueError(f"scale must be >= 1, got {raw!r}")
        out.append(val)
    if not out:
        raise ValueError("at least one scale is required")
    return out


def parse_dims(spec: str) -> List[int]:
    """Parse comma-separated vector dimensions (e.g. '128,384')."""
    out: List[int] = []
    for raw in spec.split(","):
        tok = raw.strip()
        if not tok:
            continue
        val = int(tok)
        if val < 1 or val > 16_000:
            raise ValueError(f"dimension must be in 1..=16000, got {val}")
        out.append(val)
    if not out:
        raise ValueError("at least one dimension is required")
    return out


def generate_vectors(n: int, dim: int, seed: int, normalize: bool = True) -> List[List[float]]:
    """Deterministically generate `n` synthetic `dim`-dimensional float vectors."""
    rng = random.Random(seed)
    vecs: List[List[float]] = []
    for _ in range(n):
        raw = [rng.gauss(0.0, 1.0) for _ in range(dim)]
        if normalize:
            norm = math.sqrt(sum(x * x for x in raw))
            if norm > 0.0:
                inv = 1.0 / norm
                raw = [x * inv for x in raw]
        vecs.append(raw)
    return vecs


def format_vector(vec: Sequence[float]) -> str:
    """Format a float vector as pgvector canonical text literal `[x0,x1,...]`."""
    return "[" + ",".join(f"{x:.6g}" for x in vec) + "]"


def vec_distance(metric: str, a: Sequence[float], b: Sequence[float]) -> float:
    """Reference exact distance matching pgvector operator ordering."""
    if metric == "l2":
        return sum((x - y) * (x - y) for x, y in zip(a, b))
    if metric == "ip":
        return -sum(x * y for x, y in zip(a, b))
    if metric == "cosine":
        dot = 0.0
        na = 0.0
        nb = 0.0
        for x, y in zip(a, b):
            dot += x * y
            na += x * x
            nb += y * y
        denom = math.sqrt(na * nb)
        if denom == 0.0:
            return float("nan")
        sim = max(-1.0, min(1.0, dot / denom))
        return 1.0 - sim
    raise ValueError(f"unsupported metric: {metric!r}")


def exact_knn(
    metric: str,
    dataset: Sequence[Sequence[float]],
    query: Sequence[float],
    k: int,
) -> List[int]:
    """Return 1-based row IDs of the exact top-`k` nearest neighbors."""
    if k <= 0 or not dataset:
        return []
    scored = [(vec_distance(metric, row, query), idx + 1) for idx, row in enumerate(dataset)]
    scored.sort(key=lambda pair: (math.isnan(pair[0]), pair[0], pair[1]))
    return [rid for _, rid in scored[:k]]


def compute_recall_at_k(approx_ids: Sequence[int], exact_ids: Sequence[int], k: int) -> float:
    """Return fraction of `exact_ids[:k]` recovered in `approx_ids[:k]`."""
    if k <= 0:
        return 1.0
    truth = set(exact_ids[:k])
    if not truth:
        return 1.0
    got = set(approx_ids[:k])
    return len(truth & got) / float(len(truth))


def percentile(samples: Sequence[float], p: float) -> Optional[float]:
    """Compute linear-interpolated percentile `p` in `[0, 100]`."""
    clean = sorted(float(x) for x in samples if x is not None and math.isfinite(x))
    if not clean:
        return None
    if len(clean) == 1:
        return clean[0]
    p_clamped = max(0.0, min(100.0, float(p)))
    pos = (p_clamped / 100.0) * (len(clean) - 1)
    lo = int(math.floor(pos))
    hi = min(lo + 1, len(clean) - 1)
    frac = pos - lo
    return clean[lo] + (clean[hi] - clean[lo]) * frac


@dataclasses.dataclass
class ScaleBenchResult:
    rows: int
    dim: int
    metric: str
    m: int
    ef_construction: int
    ef_search: int
    k: int
    queries: int
    load_ms: float
    build_ms: float
    build_vec_per_sec: float
    search_p50_ms: float
    search_p95_ms: float
    search_p99_ms: float
    search_qps: float
    recall_at_k: float
    recall_sample_size: int
    ground_truth_source: str


def build_report(
    results: Sequence[ScaleBenchResult],
    target: str,
    server_version: str = "",
) -> Dict[str, Any]:
    return {
        "schema_version": 1,
        "timestamp": dt.datetime.now(dt.timezone.utc).isoformat(),
        "target": target,
        "server_version": server_version,
        "environment": {
            "python": sys.version.split()[0],
            "os": platform.platform(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
        },
        "results": [dataclasses.asdict(r) for r in results],
    }


def format_table(results: Sequence[ScaleBenchResult]) -> str:
    header = (
        f"{'rows':>8} {'dim':>4} {'metric':>6} {'load_ms':>10} {'build_ms':>10} "
        f"{'vec/s':>9} {'p50_ms':>8} {'p95_ms':>8} {'p99_ms':>8} {'qps':>8} {'recall@k':>9}"
    )
    sep = "-" * len(header)
    lines = [header, sep]
    for r in results:
        lines.append(
            f"{r.rows:8d} {r.dim:4d} {r.metric:>6} {r.load_ms:10.1f} {r.build_ms:10.1f} "
            f"{r.build_vec_per_sec:9.1f} {r.search_p50_ms:8.3f} {r.search_p95_ms:8.3f} "
            f"{r.search_p99_ms:8.3f} {r.search_qps:8.1f} {r.recall_at_k:9.4f}"
        )
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Temporary PGArbor server lifecycle (when --pgarbor-bin is provided)
# ---------------------------------------------------------------------------

def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_for_port(
    host: str,
    port: int,
    timeout_s: float = 30.0,
    proc: Optional[subprocess.Popen[bytes]] = None,
) -> None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if proc is not None and proc.poll() is not None:
            stderr_out = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            raise RuntimeError(f"server exited early with code {proc.returncode}: {stderr_out.strip()}")
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.05)
    raise TimeoutError(f"server did not listen on {host}:{port} within {timeout_s}s")


def build_serve_command(binary: str, db_path: str, port: int) -> List[str]:
    return [
        binary,
        "serve",
        db_path,
        "--host",
        "127.0.0.1",
        "--port",
        str(port),
        "--auth",
        "trust",
        "--no-registry",
    ]


def start_pgarbor_server(binary: str, data_dir: str, port: int) -> subprocess.Popen[bytes]:
    env = os.environ.copy()
    db_path = os.path.join(data_dir, "bench.pga")
    if not os.path.exists(db_path):
        init_res = subprocess.run(
            [binary, "init", db_path],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            check=False,
        )
        if init_res.returncode != 0:
            err = init_res.stderr.decode("utf-8", errors="replace").strip()
            raise RuntimeError(f"pgarbor init failed (exit {init_res.returncode}): {err}")
    cmd = build_serve_command(binary, db_path, port)
    proc = subprocess.Popen(
        cmd,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        wait_for_port("127.0.0.1", port, timeout_s=30.0, proc=proc)
    except Exception:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)
        raise
    return proc


# ---------------------------------------------------------------------------
# Live benchmark execution (requires optional psycopg v3)
# ---------------------------------------------------------------------------

def run_live_cell(
    conn: Any,
    rows: int,
    dim: int,
    metric: str,
    m: int,
    ef_construction: int,
    ef_search: int,
    k: int,
    n_queries: int,
    recall_sample: int,
    batch_size: int,
    seed: int,
) -> ScaleBenchResult:
    opclass, op = METRIC_INFO[metric]
    table = f"bench_vec_{rows}_{dim}_{metric}"
    idx = f"{table}_hnsw_idx"

    # For very large scales, sample ground truth from the DB seq scan with index disabled
    # so we don't hold 100k * 384 Python float lists in memory unnecessarily.
    use_python_gt = rows * dim <= 10_000 * 384
    data_vecs: List[List[float]] = []
    if use_python_gt:
        data_vecs = generate_vectors(rows, dim, seed=seed, normalize=(metric == "cosine"))
        query_vecs = generate_vectors(n_queries, dim, seed=seed + 10_000, normalize=(metric == "cosine"))
    else:
        query_vecs = generate_vectors(n_queries, dim, seed=seed + 10_000, normalize=(metric == "cosine"))

    with conn.cursor() as cur:
        cur.execute("CREATE EXTENSION IF NOT EXISTS vector")
        cur.execute(f"DROP TABLE IF EXISTS {table}")
        cur.execute(f"CREATE TABLE {table} (id integer PRIMARY KEY, embedding vector({dim}))")

        # 1. Load rows
        t_load_start = time.perf_counter()
        rng = random.Random(seed)
        if use_python_gt:
            for start in range(0, rows, batch_size):
                end = min(start + batch_size, rows)
                values_sql = ",".join(
                    f"({i + 1}, '{format_vector(data_vecs[i])}'::vector)"
                    for i in range(start, end)
                )
                cur.execute(f"INSERT INTO {table} (id, embedding) VALUES {values_sql}")
        else:
            norm_cos = metric == "cosine"
            for start in range(0, rows, batch_size):
                end = min(start + batch_size, rows)
                parts: List[str] = []
                for i in range(start, end):
                    raw = [rng.gauss(0.0, 1.0) for _ in range(dim)]
                    if norm_cos:
                        norm = math.sqrt(sum(x * x for x in raw))
                        if norm > 0.0:
                            inv = 1.0 / norm
                            raw = [x * inv for x in raw]
                    parts.append(f"({i + 1}, '{format_vector(raw)}'::vector)")
                cur.execute(f"INSERT INTO {table} (id, embedding) VALUES {','.join(parts)}")
        t_load_end = time.perf_counter()
        load_ms = (t_load_end - t_load_start) * 1000.0

        # 2. Build HNSW index
        t_build_start = time.perf_counter()
        cur.execute(
            f"CREATE INDEX {idx} ON {table} USING hnsw (embedding {opclass}) "
            f"WITH (m = {m}, ef_construction = {ef_construction})"
        )
        t_build_end = time.perf_counter()
        build_ms = (t_build_end - t_build_start) * 1000.0
        build_vps = rows / max(build_ms / 1000.0, 1e-9)

        # 3. Compute exact ground truth for recall evaluation
        n_recall = min(recall_sample, n_queries)
        truth_ids: List[List[int]] = []
        if use_python_gt:
            gt_source = "python_exact"
            for q in query_vecs[:n_recall]:
                truth_ids.append(exact_knn(metric, data_vecs, q, k))
        else:
            gt_source = "sql_seqscan"
            cur.execute("SET enable_indexscan = off")
            for q in query_vecs[:n_recall]:
                qlit = format_vector(q)
                cur.execute(
                    f"SELECT id FROM {table} ORDER BY embedding {op} %s::vector LIMIT %s",
                    (qlit, k),
                )
                truth_ids.append([int(row[0]) for row in cur.fetchall()])
            cur.execute("SET enable_indexscan = on")

        # 4. Warm up & time HNSW KNN queries
        cur.execute(f"SET hnsw.ef_search = {ef_search}")
        query_lits = [format_vector(q) for q in query_vecs]
        warmup = min(5, len(query_lits))
        for qlit in query_lits[:warmup]:
            cur.execute(
                f"SELECT id FROM {table} ORDER BY embedding {op} %s::vector LIMIT %s",
                (qlit, k),
            )
            cur.fetchall()

        latencies_ms: List[float] = []
        recalls: List[float] = []
        t_all_start = time.perf_counter()
        for qi, qlit in enumerate(query_lits):
            t0 = time.perf_counter()
            cur.execute(
                f"SELECT id FROM {table} ORDER BY embedding {op} %s::vector LIMIT %s",
                (qlit, k),
            )
            approx = [int(row[0]) for row in cur.fetchall()]
            t1 = time.perf_counter()
            latencies_ms.append((t1 - t0) * 1000.0)
            if qi < n_recall:
                recalls.append(compute_recall_at_k(approx, truth_ids[qi], k))
        t_all_end = time.perf_counter()
        total_s = max(t_all_end - t_all_start, 1e-9)

        cur.execute(f"DROP TABLE IF EXISTS {table}")

    return ScaleBenchResult(
        rows=rows,
        dim=dim,
        metric=metric,
        m=m,
        ef_construction=ef_construction,
        ef_search=ef_search,
        k=k,
        queries=len(query_lits),
        load_ms=load_ms,
        build_ms=build_ms,
        build_vec_per_sec=build_vps,
        search_p50_ms=percentile(latencies_ms, 50.0) or 0.0,
        search_p95_ms=percentile(latencies_ms, 95.0) or 0.0,
        search_p99_ms=percentile(latencies_ms, 99.0) or 0.0,
        search_qps=len(query_lits) / total_s,
        recall_at_k=statistics.fmean(recalls) if recalls else 0.0,
        recall_sample_size=n_recall,
        ground_truth_source=gt_source,
    )


# ---------------------------------------------------------------------------
# Stdlib-only self-test
# ---------------------------------------------------------------------------

def run_self_test() -> int:
    # 1. Scale / dim parsing
    assert parse_scales("10k,100k") == [10_000, 100_000]
    assert parse_scales("1_000, 2k, 1m") == [1_000, 2_000, 1_000_000]
    assert parse_dims("128,384") == [128, 384]
    for bad in ("", "0", "-5"):
        try:
            parse_scales(bad)
            raise AssertionError(f"expected ValueError for scale {bad!r}")
        except ValueError:
            pass
    for bad in ("", "0", "16001"):
        try:
            parse_dims(bad)
            raise AssertionError(f"expected ValueError for dim {bad!r}")
        except ValueError:
            pass

    # 2. Vector generation, normalization, formatting
    vecs = generate_vectors(32, 16, seed=42, normalize=True)
    assert len(vecs) == 32 and all(len(v) == 16 for v in vecs)
    vecs_again = generate_vectors(32, 16, seed=42, normalize=True)
    assert vecs == vecs_again, "vector generation must be deterministic"
    for v in vecs:
        norm = math.sqrt(sum(x * x for x in v))
        assert abs(norm - 1.0) < 1e-12, f"expected unit vector, got norm={norm}"
    lit = format_vector([1.0, -2.5, 0.0])
    assert lit.startswith("[") and lit.endswith("]") and lit.count(",") == 2

    # 3. Distance functions & edge cases
    assert abs(vec_distance("l2", [1.0, 0.0], [0.0, 1.0]) - 2.0) < 1e-12
    assert abs(vec_distance("cosine", [1.0, 0.0], [0.0, 1.0]) - 1.0) < 1e-12
    assert abs(vec_distance("cosine", [2.0, 0.0], [5.0, 0.0]) - 0.0) < 1e-12
    assert math.isnan(vec_distance("cosine", [0.0, 0.0], [1.0, 0.0]))
    assert abs(vec_distance("ip", [1.0, 2.0], [3.0, 4.0]) - (-11.0)) < 1e-12

    # 4. Exact KNN and recall@k
    truth = exact_knn("cosine", vecs, vecs[7], k=10)
    assert len(truth) == 10 and truth[0] == 8  # 1-based row ID for vecs[7]
    assert compute_recall_at_k(truth, truth, 10) == 1.0
    assert abs(compute_recall_at_k(truth[:5] + [999] * 5, truth, 10) - 0.5) < 1e-12
    assert compute_recall_at_k([900 + i for i in range(10)], truth, 10) == 0.0
    assert compute_recall_at_k([], truth, 0) == 1.0

    # 5. Percentile math
    assert percentile([], 50.0) is None
    assert percentile([42.0], 99.0) == 42.0
    data = [1.0, 2.0, 3.0, 4.0, 5.0]
    assert abs((percentile(data, 50.0) or 0.0) - 3.0) < 1e-12
    assert abs((percentile(data, 0.0) or 0.0) - 1.0) < 1e-12
    assert abs((percentile(data, 100.0) or 0.0) - 5.0) < 1e-12
    assert abs((percentile(list(reversed(data)), 95.0) or 0.0) - 4.8) < 1e-12

    # 6. End-to-end synthetic timing & JSON report / table formatting
    queries = generate_vectors(10, 16, seed=99, normalize=True)
    t0 = time.perf_counter()
    lats: List[float] = []
    recs: List[float] = []
    for q in queries:
        qs = time.perf_counter()
        top = exact_knn("l2", vecs, q, k=10)
        lats.append((time.perf_counter() - qs) * 1000.0)
        recs.append(compute_recall_at_k(top, top, 10))
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    sample = ScaleBenchResult(
        rows=len(vecs),
        dim=16,
        metric="l2",
        m=16,
        ef_construction=64,
        ef_search=40,
        k=10,
        queries=len(queries),
        load_ms=0.0,
        build_ms=elapsed_ms,
        build_vec_per_sec=len(vecs) / max(elapsed_ms / 1000.0, 1e-9),
        search_p50_ms=percentile(lats, 50.0) or 0.0,
        search_p95_ms=percentile(lats, 95.0) or 0.0,
        search_p99_ms=percentile(lats, 99.0) or 0.0,
        search_qps=len(queries) / max(sum(lats) / 1000.0, 1e-9),
        recall_at_k=statistics.fmean(recs),
        recall_sample_size=len(recs),
        ground_truth_source="python_exact",
    )
    report = build_report([sample], target="self-test", server_version="none")
    encoded = json.dumps(report)
    decoded = json.loads(encoded)
    assert decoded["results"][0]["recall_at_k"] == 1.0
    table = format_table([sample])
    assert "recall@k" in table and "1.0000" in table

    # 7. Server CLI command builder matches `pgarbor serve <db.pga> --host ... --port ... --auth trust`
    cmd = build_serve_command("/bin/pgarbor", "/tmp/bench.pga", 55432)
    assert cmd == [
        "/bin/pgarbor",
        "serve",
        "/tmp/bench.pga",
        "--host",
        "127.0.0.1",
        "--port",
        "55432",
        "--auth",
        "trust",
        "--no-registry",
    ]

    print("bench_vector_scale.py self-test: OK (7/7 checks passed)")
    return 0


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="PGArbor pgvector HNSW 10k/100k scale benchmark (vector(128)/vector(384))."
    )
    parser.add_argument("--self-test", action="store_true", help="Run stdlib-only self-test and exit.")
    parser.add_argument("--dsn", help="PostgreSQL/PGArbor connection DSN (requires psycopg v3).")
    parser.add_argument("--pgarbor-bin", help="Path to pgarbor binary to launch temporarily.")
    parser.add_argument("--scales", default="10k,100k", help="Comma-separated row counts (default: 10k,100k).")
    parser.add_argument("--dims", default="128,384", help="Comma-separated dimensions (default: 128,384).")
    parser.add_argument("--metric", choices=sorted(METRIC_INFO), default="cosine", help="Distance metric.")
    parser.add_argument("--m", type=int, default=16, help="HNSW m parameter (default: 16).")
    parser.add_argument("--ef-construction", type=int, default=64, help="HNSW ef_construction (default: 64).")
    parser.add_argument("--ef-search", type=int, default=40, help="HNSW ef_search (default: 40).")
    parser.add_argument("--k", type=int, default=10, help="Top-k neighbors (default: 10).")
    parser.add_argument("--queries", type=int, default=100, help="Timed query count per cell (default: 100).")
    parser.add_argument(
        "--recall-sample",
        type=int,
        default=20,
        help="Queries checked against exact ground truth for recall@k (default: 20).",
    )
    parser.add_argument("--batch-size", type=int, default=500, help="Rows per INSERT batch (default: 500).")
    parser.add_argument("--seed", type=int, default=138, help="Deterministic RNG seed (default: 138).")
    parser.add_argument("--json", dest="json_path", help="Write JSON report to this path.")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    if not args.dsn and not args.pgarbor_bin:
        parser.error("provide --dsn, --pgarbor-bin, or --self-test")
    if args.dsn and args.pgarbor_bin:
        parser.error("specify only one of --dsn or --pgarbor-bin")

    try:
        import psycopg  # type: ignore[import-not-found]
    except ImportError:
        print(
            "error: live benchmark requires psycopg v3; install via harness venv or run with "
            "`uv run --no-project --with 'psycopg[binary]' python3 scripts/bench_vector_scale.py ...`",
            file=sys.stderr,
        )
        return 2

    scales = parse_scales(args.scales)
    dims = parse_dims(args.dims)
    results: List[ScaleBenchResult] = []
    server_version = ""
    proc: Optional[subprocess.Popen[bytes]] = None
    tmp_dir: Optional[tempfile.TemporaryDirectory[str]] = None

    try:
        if args.pgarbor_bin:
            tmp_dir = tempfile.TemporaryDirectory(prefix="pgarbor-vec-bench-")
            port = find_free_port()
            proc = start_pgarbor_server(args.pgarbor_bin, tmp_dir.name, port)
            dsn = f"postgresql://postgres:postgres@127.0.0.1:{port}/postgres"
            target = f"pgarbor:{args.pgarbor_bin}"
        else:
            dsn = args.dsn
            target = dsn

        with psycopg.connect(dsn, autocommit=True) as conn:
            with conn.cursor() as cur:
                cur.execute("SELECT version()")
                row = cur.fetchone()
                server_version = str(row[0]) if row else ""
            for rows in scales:
                for dim in dims:
                    print(
                        f"running rows={rows} dim={dim} metric={args.metric} "
                        f"m={args.m} ef_c={args.ef_construction} ef_s={args.ef_search} ...",
                        file=sys.stderr,
                    )
                    res = run_live_cell(
                        conn=conn,
                        rows=rows,
                        dim=dim,
                        metric=args.metric,
                        m=args.m,
                        ef_construction=args.ef_construction,
                        ef_search=args.ef_search,
                        k=args.k,
                        n_queries=args.queries,
                        recall_sample=args.recall_sample,
                        batch_size=args.batch_size,
                        seed=args.seed,
                    )
                    results.append(res)
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        if tmp_dir is not None:
            tmp_dir.cleanup()

    print(format_table(results))
    if args.json_path:
        report = build_report(results, target=target, server_version=server_version)
        with open(args.json_path, "w", encoding="utf-8") as fh:
            json.dump(report, fh, indent=2)
            fh.write("\n")
        print(f"wrote JSON report to {args.json_path}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
