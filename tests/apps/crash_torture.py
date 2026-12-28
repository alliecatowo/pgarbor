#!/usr/bin/env python3
"""Real SIGKILL (kill -9) crash-recovery torture harness for PGArbor.

Two modes:
  1. --self-test (zero live server or third-party deps required):
     validates ledger invariants, missing/ghost/mismatch detection, branch
     isolation checks, KNN recall verification, CLI parsing, and summary output.
  2. Live mode (--pgarbor-bin <bin> [--rounds 5] [--json <path>]):
     initializes a fresh `.pga` database with a ledger table, a pgvector HNSW
     table, and a secondary copy-on-write branch (`ct_secondary`), then runs
     repeated rounds of concurrent workload + mid-flight SIGKILL + `doctor` +
     secondary-branch isolation check + restart + full invariant verification.

Live mode requires `psycopg` (v3):
  uv run --no-project --with 'psycopg[binary]' python3 tests/apps/crash_torture.py \\
    --pgarbor-bin /path/to/pgarbor --rounds 5 --json /path/to/report.json
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import json
import math
import os
from pathlib import Path
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any


DEFAULT_VECTOR_DIM = 8
DEFAULT_VECTOR_COUNT = 64
DEFAULT_KNN_K = 5
SECONDARY_BRANCH = "ct_secondary"


@dataclass(frozen=True)
class LedgerEntry:
    row_id: str
    worker: str
    round_no: int
    kind: str
    payload: str


@dataclass
class LedgerTracker:
    """Thread-safe ground truth for committed, rolled-back, and in-flight rows."""

    committed: dict[str, LedgerEntry] = field(default_factory=dict)
    must_not_exist: set[str] = field(default_factory=set)
    in_flight: set[str] = field(default_factory=set)
    committed_regular: int = 0
    committed_savepoint_outer: int = 0
    committed_2pc: int = 0
    rolled_back_full: int = 0
    rolled_back_savepoint: int = 0
    rolled_back_2pc: int = 0
    vacuums: int = 0
    vector_updates: int = 0
    _lock: threading.Lock = field(default_factory=threading.Lock, repr=False)

    def mark_in_flight(self, row_id: str) -> None:
        with self._lock:
            self.in_flight.add(row_id)

    def mark_committed(self, entry: LedgerEntry) -> None:
        with self._lock:
            self.in_flight.discard(entry.row_id)
            if entry.row_id in self.must_not_exist:
                raise AssertionError(f"row {entry.row_id} marked both committed and must_not_exist")
            self.committed[entry.row_id] = entry
            if entry.kind == "regular":
                self.committed_regular += 1
            elif entry.kind == "savepoint_outer":
                self.committed_savepoint_outer += 1
            elif entry.kind == "2pc_commit":
                self.committed_2pc += 1

    def mark_must_not_exist(self, row_id: str, reason: str) -> None:
        with self._lock:
            self.in_flight.discard(row_id)
            if row_id in self.committed:
                raise AssertionError(f"row {row_id} marked both must_not_exist and committed")
            self.must_not_exist.add(row_id)
            if reason == "full_rollback":
                self.rolled_back_full += 1
            elif reason == "savepoint_rollback":
                self.rolled_back_savepoint += 1
            elif reason == "2pc_rollback":
                self.rolled_back_2pc += 1

    def record_vacuum(self) -> None:
        with self._lock:
            self.vacuums += 1

    def record_vector_update(self) -> None:
        with self._lock:
            self.vector_updates += 1

    def snapshot_counts(self) -> dict[str, int]:
        with self._lock:
            return {
                "committed_total": len(self.committed),
                "committed_regular": self.committed_regular,
                "committed_savepoint_outer": self.committed_savepoint_outer,
                "committed_2pc": self.committed_2pc,
                "must_not_exist_total": len(self.must_not_exist),
                "rolled_back_full": self.rolled_back_full,
                "rolled_back_savepoint": self.rolled_back_savepoint,
                "rolled_back_2pc": self.rolled_back_2pc,
                "in_flight_ambiguous": len(self.in_flight),
                "vacuums": self.vacuums,
                "vector_updates": self.vector_updates,
            }

    def snapshot_expected(self) -> tuple[dict[str, LedgerEntry], set[str]]:
        with self._lock:
            return dict(self.committed), set(self.must_not_exist)


def verify_ledger_rows(
    committed: dict[str, LedgerEntry],
    must_not_exist: set[str],
    actual_rows: list[tuple[str, str, int, str, str]],
) -> list[str]:
    """Validate database rows against tracked committed and must-not-exist invariants."""
    errors: list[str] = []
    seen: dict[str, tuple[str, str, int, str, str]] = {}
    duplicates: list[str] = []

    for row in actual_rows:
        row_id = row[0]
        if row_id in seen:
            duplicates.append(row_id)
        seen[row_id] = row

    if duplicates:
        errors.append(f"duplicate ledger row ids detected ({len(duplicates)}): {duplicates[:5]}")

    missing: list[str] = []
    mismatched: list[str] = []
    for row_id, exp in committed.items():
        got = seen.get(row_id)
        if got is None:
            missing.append(row_id)
        else:
            expected_tuple = (exp.row_id, exp.worker, exp.round_no, exp.kind, exp.payload)
            if got != expected_tuple:
                mismatched.append(f"{row_id}: expected {expected_tuple!r}, got {got!r}")

    if missing:
        errors.append(f"LOST {len(missing)} committed row(s): {missing[:10]}")
    if mismatched:
        errors.append(f"MISMATCHED {len(mismatched)} committed row(s): {mismatched[:5]}")

    ghosts = sorted(row_id for row_id in must_not_exist if row_id in seen)
    if ghosts:
        errors.append(f"GHOST {len(ghosts)} rolled-back/uncommitted row(s) survived crash: {ghosts[:10]}")

    return errors


def verify_branch_isolation(
    secondary_sentinels: list[tuple[str, str]],
    expected_sentinels: list[tuple[str, str]],
    secondary_ledger_count: int,
    main_sentinels: list[tuple[str, str]],
    expected_main_sentinels: list[tuple[str, str]],
) -> list[str]:
    """Validate that secondary branch writes stayed isolated and main writes did not leak."""
    errors: list[str] = []
    if sorted(secondary_sentinels) != sorted(expected_sentinels):
        errors.append(
            f"secondary branch sentinel drift: expected {sorted(expected_sentinels)!r}, "
            f"got {sorted(secondary_sentinels)!r}"
        )
    if secondary_ledger_count != 0:
        errors.append(
            f"secondary branch isolation violated: saw {secondary_ledger_count} rows from main's ct_ledger"
        )
    if sorted(main_sentinels) != sorted(expected_main_sentinels):
        errors.append(
            f"main branch sentinel drift: expected {sorted(expected_main_sentinels)!r}, "
            f"got {sorted(main_sentinels)!r}"
        )
    return errors


def l2_distance_sq(a: list[float], b: list[float]) -> float:
    return sum((x - y) * (x - y) for x, y in zip(a, b, strict=True))


def brute_force_knn(vectors: dict[int, list[float]], query: list[float], k: int) -> list[tuple[int, float]]:
    scored = [(vid, math.sqrt(l2_distance_sq(vec, query))) for vid, vec in vectors.items()]
    scored.sort(key=lambda item: (item[1], item[0]))
    return scored[:k]


def verify_knn_accuracy(
    hnsw_rows: list[tuple[int, float]],
    all_vectors: dict[int, list[float]],
    query: list[float],
    k: int,
) -> tuple[bool, float, str]:
    """Verify HNSW KNN rows match exact brute-force L2 distances (tie-aware)."""
    if len(hnsw_rows) != min(k, len(all_vectors)):
        return False, 0.0, f"expected {min(k, len(all_vectors))} KNN rows, got {len(hnsw_rows)}"
    exact = brute_force_knn(all_vectors, query, k)
    if not exact:
        return True, 1.0, "empty vector set"

    kth_dist = exact[-1][1]
    exact_ids = {vid for vid, _ in exact}
    tol = 1e-4

    # Tie-aware match: any returned vector within kth_dist + tol is acceptable,
    # and compute strict recall against exact top-k ids as well.
    bad_dists: list[str] = []
    for vid, dist in hnsw_rows:
        if vid not in all_vectors:
            return False, 0.0, f"HNSW returned unknown vector id {vid}"
        true_dist = math.sqrt(l2_distance_sq(all_vectors[vid], query))
        if abs(dist - true_dist) > tol:
            bad_dists.append(f"id={vid} reported={dist:.6f} true={true_dist:.6f}")
        if true_dist > kth_dist + tol:
            bad_dists.append(f"id={vid} dist={true_dist:.6f} > exact_kth={kth_dist:.6f}")

    overlap = sum(1 for vid, _ in hnsw_rows if vid in exact_ids)
    recall = overlap / len(exact)
    if bad_dists:
        return False, recall, f"KNN inaccuracy: {bad_dists[:5]}"
    return True, recall, f"recall@{len(exact)}={recall:.4f} (distance-exact)"


def format_summary(report: dict[str, Any]) -> str:
    """Format a concise human-readable summary of a torture report."""
    lines = [
        f"Crash torture status: {'PASS' if report['ok'] else 'FAIL'}",
        f"  rounds completed : {report['rounds_completed']} / {report['rounds_requested']}",
        f"  committed verified: {report['totals']['committed_total']} "
        f"(regular={report['totals']['committed_regular']}, "
        f"savepoint_outer={report['totals']['committed_savepoint_outer']}, "
        f"2pc={report['totals']['committed_2pc']})",
        f"  must-not-exist   : {report['totals']['must_not_exist_total']} "
        f"(rollback={report['totals']['rolled_back_full']}, "
        f"savepoint={report['totals']['rolled_back_savepoint']}, "
        f"2pc_rollback={report['totals']['rolled_back_2pc']})",
        f"  vacuums / vecupd : {report['totals']['vacuums']} / {report['totals']['vector_updates']}",
        f"  doctor exit codes: {[r['doctor_exit_code'] for r in report['rounds']]}",
        f"  cold startup ms  : {report.get('startup_ms', 'n/a')}",
        f"  idle rss kb      : {report.get('idle_rss_kb', 'n/a')}",
    ]
    if report.get("errors"):
        lines.append("  ERRORS:")
        for err in report["errors"]:
            lines.append(f"    - {err}")
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Real SIGKILL (kill -9) crash-recovery torture harness for PGArbor."
    )
    parser.add_argument("--self-test", action="store_true", help="Run pure-stdlib self-tests and exit.")
    parser.add_argument("--pgarbor-bin", type=Path, help="Path to the pgarbor binary.")
    parser.add_argument("--rounds", type=int, default=5, help="Number of SIGKILL crash/recovery rounds.")
    parser.add_argument("--writers", type=int, default=4, help="Number of concurrent writer threads.")
    parser.add_argument(
        "--min-flight-s",
        type=float,
        default=0.45,
        help="Minimum active workload seconds before firing SIGKILL each round.",
    )
    parser.add_argument(
        "--max-flight-s",
        type=float,
        default=0.85,
        help="Maximum active workload seconds before firing SIGKILL each round.",
    )
    parser.add_argument("--seed", type=int, default=20261228, help="Deterministic RNG seed.")
    parser.add_argument("--work-dir", type=Path, help="Optional directory for temporary database files.")
    parser.add_argument("--keep-dir", action="store_true", help="Keep temporary work directory after exit.")
    parser.add_argument("--json", type=Path, help="Write full JSON report to this path.")
    args = parser.parse_args(argv)
    if not args.self_test and not args.pgarbor_bin:
        parser.error("--pgarbor-bin is required unless --self-test is specified")
    if args.rounds < 1:
        parser.error("--rounds must be >= 1")
    if args.writers < 1:
        parser.error("--writers must be >= 1")
    if args.min_flight_s <= 0 or args.max_flight_s < args.min_flight_s:
        parser.error("invalid flight window (--min-flight-s / --max-flight-s)")
    return args


def run_self_test() -> int:
    """Validate all invariants, detectors, CLI parsing, and summary formatting without a live DB."""
    # 1. Ledger invariants: clean pass + in-flight ambiguous row ignored.
    tracker = LedgerTracker()
    e1 = LedgerEntry("r1-w0-1", "w0", 1, "regular", "p1")
    e2 = LedgerEntry("r1-2pc-1", "2pc", 1, "2pc_commit", "p2")
    e3 = LedgerEntry("r1-sp-1", "sp", 1, "savepoint_outer", "p3")
    tracker.mark_in_flight("r1-inflight-1")
    tracker.mark_committed(e1)
    tracker.mark_committed(e2)
    tracker.mark_committed(e3)
    tracker.mark_must_not_exist("r1-rb-1", "full_rollback")
    tracker.mark_must_not_exist("r1-sp-rb-1", "savepoint_rollback")
    tracker.mark_must_not_exist("r1-2pc-rb-1", "2pc_rollback")
    committed, must_not_exist = tracker.snapshot_expected()

    good_rows = [
        ("r1-w0-1", "w0", 1, "regular", "p1"),
        ("r1-2pc-1", "2pc", 1, "2pc_commit", "p2"),
        ("r1-sp-1", "sp", 1, "savepoint_outer", "p3"),
        ("r1-inflight-1", "w1", 1, "regular", "maybe"),
    ]
    assert verify_ledger_rows(committed, must_not_exist, good_rows) == []

    # 2. Lost committed row detection.
    lost_errs = verify_ledger_rows(committed, must_not_exist, good_rows[1:])
    assert any("LOST 1" in e for e in lost_errs), lost_errs

    # 3. Ghost rolled-back row detection.
    ghost_rows = [*good_rows, ("r1-sp-rb-1", "sp", 1, "savepoint_inner", "bad")]
    ghost_errs = verify_ledger_rows(committed, must_not_exist, ghost_rows)
    assert any("GHOST 1" in e for e in ghost_errs), ghost_errs

    # 4. Payload mismatch & duplicate detection.
    mismatch_rows = [
        ("r1-w0-1", "w0", 1, "regular", "CORRUPTED"),
        ("r1-w0-1", "w0", 1, "regular", "CORRUPTED"),
        good_rows[1],
        good_rows[2],
    ]
    mm_errs = verify_ledger_rows(committed, must_not_exist, mismatch_rows)
    assert any("duplicate" in e for e in mm_errs), mm_errs
    assert any("MISMATCHED 1" in e for e in mm_errs), mm_errs

    # 5. Branch isolation check.
    assert verify_branch_isolation(
        [("sec", "v1")], [("sec", "v1")], 0, [("main", "m0")], [("main", "m0")]
    ) == []
    iso_errs = verify_branch_isolation(
        [("sec", "v1")], [("sec", "v1")], 3, [("main", "wrong")], [("main", "m0")]
    )
    assert len(iso_errs) == 2, iso_errs

    # 6. KNN accuracy check (exact + inaccurate detection).
    vecs = {0: [0.0, 0.0], 1: [1.0, 0.0], 2: [0.0, 2.0], 3: [5.0, 5.0]}
    q = [0.1, 0.0]
    exact = brute_force_knn(vecs, q, 2)
    ok, recall, _ = verify_knn_accuracy(exact, vecs, q, 2)
    assert ok and recall == 1.0
    bad_ok, _, msg = verify_knn_accuracy([(3, math.sqrt(l2_distance_sq(vecs[3], q))), (0, 0.1)], vecs, q, 2)
    assert not bad_ok and "KNN inaccuracy" in msg

    # 7. CLI parsing & summary formatting.
    ns = parse_args(["--self-test"])
    assert ns.self_test is True
    ns2 = parse_args(["--pgarbor-bin", "pgarbor", "--rounds", "5", "--json", "out.json"])
    assert ns2.rounds == 5 and ns2.json == Path("out.json")
    summary = format_summary(
        {
            "ok": True,
            "rounds_completed": 2,
            "rounds_requested": 2,
            "totals": tracker.snapshot_counts(),
            "rounds": [{"doctor_exit_code": 0}, {"doctor_exit_code": 0}],
            "startup_ms": 40.5,
            "idle_rss_kb": 12345,
            "errors": [],
        }
    )
    assert "Crash torture status: PASS" in summary
    assert "doctor exit codes: [0, 0]" in summary
    assert "2pc=1" in summary

    print("crash_torture.py --self-test: PASS (7/7 checks)")
    return 0


# ---------------------------------------------------------------------------
# Live SIGKILL torture helpers
# ---------------------------------------------------------------------------


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def vec_literal(vec: list[float]) -> str:
    return "[" + ",".join(f"{x:.6f}" for x in vec) + "]"


def parse_vec_literal(text: str) -> list[float]:
    stripped = text.strip().strip("[]")
    if not stripped:
        return []
    return [float(part) for part in stripped.split(",")]


def read_rss_kb(pid: int) -> int | None:
    try:
        out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip()
        return int(out) if out else None
    except Exception:
        return None


def start_server(
    pgarbor_bin: Path,
    db_path: Path,
    port: int,
    log_path: Path,
) -> tuple[subprocess.Popen[bytes], float]:
    log_file = log_path.open("ab")
    cmd = [
        str(pgarbor_bin),
        "serve",
        str(db_path),
        "--host",
        "127.0.0.1",
        "--port",
        str(port),
        "--auth",
        "trust",
        "-c",
        "fsync=on",
        "-c",
        "synchronous_commit=on",
        "-c",
        "max_prepared_transactions=16",
    ]
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, stdout=log_file, stderr=subprocess.STDOUT)
    log_file.close()

    deadline = time.monotonic() + 20.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"pgarbor serve exited early with code {proc.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                elapsed_ms = (time.perf_counter() - t0) * 1000.0
                return proc, elapsed_ms
        except OSError:
            time.sleep(0.01)
    proc.kill()
    proc.wait(timeout=5)
    raise RuntimeError("timed out waiting for pgarbor serve to accept TCP connections")


def sigkill_server(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is None:
        os.kill(proc.pid, signal.SIGKILL)
    proc.wait(timeout=10)


def stop_server_graceful(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.kill(proc.pid, signal.SIGKILL)
            proc.wait(timeout=5)


def run_doctor(pgarbor_bin: Path, db_path: Path) -> tuple[int, dict[str, Any]]:
    proc = subprocess.run(
        [str(pgarbor_bin), "doctor", str(db_path), "--json"],
        capture_output=True,
        text=True,
        timeout=30,
    )
    parsed: dict[str, Any] = {}
    if proc.stdout.strip():
        try:
            parsed = json.loads(proc.stdout)
        except json.JSONDecodeError:
            parsed = {"raw_stdout": proc.stdout.strip()}
    if proc.stderr.strip():
        parsed["stderr"] = proc.stderr.strip()
    return proc.returncode, parsed


def run_exec_json(pgarbor_bin: Path, db_path: Path, branch: str, sql: str) -> list[dict[str, Any]]:
    proc = subprocess.run(
        [str(pgarbor_bin), "exec", str(db_path), "-b", branch, "--format", "json", "-c", sql],
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"pgarbor exec -b {branch} failed (rc={proc.returncode}): {proc.stderr.strip()}")
    raw = proc.stdout.strip()
    if not raw:
        return []
    data = json.loads(raw)
    if isinstance(data, list):
        return data
    if isinstance(data, dict) and "rows" in data:
        cols = data.get("columns", [])
        return [dict(zip(cols, row, strict=False)) for row in data["rows"]]
    return []


def init_database(
    pgarbor_bin: Path,
    db_path: Path,
    port: int,
    log_path: Path,
    rng: random.Random,
) -> tuple[float, int | None, list[tuple[str, str]], list[tuple[str, str]]]:
    init_t0 = time.perf_counter()
    subprocess.run([str(pgarbor_bin), "init", str(db_path)], check=True, capture_output=True, text=True)
    init_ms = (time.perf_counter() - init_t0) * 1000.0

    import psycopg

    proc, ready_ms = start_server(pgarbor_bin, db_path, port, log_path)
    startup_ms = init_ms + ready_ms
    idle_rss_kb = read_rss_kb(proc.pid)

    main_sentinels = [("main-origin", "alive")]
    sec_sentinels = [("sec-only", "isolated")]

    try:
        with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True) as conn:
            conn.execute("CREATE EXTENSION IF NOT EXISTS vector")
            conn.execute(
                """
                CREATE TABLE ct_ledger (
                    row_id text PRIMARY KEY,
                    worker text NOT NULL,
                    round_no integer NOT NULL,
                    kind text NOT NULL,
                    payload text NOT NULL
                )
                """
            )
            conn.execute(
                f"""
                CREATE TABLE ct_vectors (
                    id integer PRIMARY KEY,
                    embedding vector({DEFAULT_VECTOR_DIM}) NOT NULL
                )
                """
            )
            with conn.cursor() as cur:
                for vid in range(DEFAULT_VECTOR_COUNT):
                    vec = [round(rng.uniform(-1.0, 1.0), 6) for _ in range(DEFAULT_VECTOR_DIM)]
                    cur.execute(
                        "INSERT INTO ct_vectors (id, embedding) VALUES (%s, %s::vector)",
                        (vid, vec_literal(vec)),
                    )
            conn.execute(
                "CREATE INDEX ct_vectors_hnsw ON ct_vectors USING hnsw (embedding vector_l2_ops)"
            )
            conn.execute("CREATE TABLE ct_branch_sentinel (k text PRIMARY KEY, v text NOT NULL)")
            conn.execute("INSERT INTO ct_branch_sentinel (k, v) VALUES ('main-origin', 'alive')")
            # Fork secondary branch before main starts torture writes (must run outside txn block).
            conn.execute(f"SELECT pgarbor_create_branch('{SECONDARY_BRANCH}')")
    finally:
        stop_server_graceful(proc)

    # Write a branch-exclusive sentinel on ct_secondary and verify it does not leak to main.
    subprocess.run(
        [
            str(pgarbor_bin),
            "exec",
            str(db_path),
            "-b",
            SECONDARY_BRANCH,
            "-c",
            "INSERT INTO ct_branch_sentinel (k, v) VALUES ('sec-only', 'isolated')",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    return startup_ms, idle_rss_kb, main_sentinels, sec_sentinels


def run_live_torture(args: argparse.Namespace) -> int:
    import psycopg

    pgarbor_bin = args.pgarbor_bin.resolve()
    if not pgarbor_bin.exists():
        print(f"error: pgarbor binary not found: {pgarbor_bin}", file=sys.stderr)
        return 2

    rng = random.Random(args.seed)
    created_tmp = args.work_dir is None
    work_dir = args.work_dir.resolve() if args.work_dir else Path(tempfile.mkdtemp(prefix="pgarbor-ct-"))
    work_dir.mkdir(parents=True, exist_ok=True)
    db_path = work_dir / "torture.pga"
    log_path = work_dir / "serve.log"
    port = free_port()

    tracker = LedgerTracker()
    round_reports: list[dict[str, Any]] = []
    global_errors: list[str] = []
    startup_ms: float | None = None
    idle_rss_kb: int | None = None

    try:
        startup_ms, idle_rss_kb, main_sentinels, sec_sentinels = init_database(
            pgarbor_bin, db_path, port, log_path, rng
        )
        # Seed expected secondary sentinel alongside inherited main sentinel.
        expected_sec_sentinels = [*main_sentinels, *sec_sentinels]

        for round_no in range(1, args.rounds + 1):
            proc, restart_ms = start_server(pgarbor_bin, db_path, port, log_path)
            stop_evt = threading.Event()
            active_evt = threading.Event()
            round_committed_before = tracker.snapshot_counts()["committed_total"]
            round_2pc_before = tracker.snapshot_counts()["committed_2pc"]
            round_rb_before = tracker.snapshot_counts()["must_not_exist_total"]
            worker_fatal: list[str] = []

            def connect(autocommit: bool = False) -> psycopg.Connection[Any]:
                return psycopg.connect(
                    host="127.0.0.1",
                    port=port,
                    user="postgres",
                    dbname="postgres",
                    autocommit=autocommit,
                    connect_timeout=5,
                )

            def writer_worker(wid: int) -> None:
                worker_name = f"writer-{wid}"
                seq = 0
                try:
                    with connect(autocommit=False) as conn:
                        while not stop_evt.is_set():
                            seq += 1
                            row_id = f"r{round_no}-w{wid}-{seq}"
                            payload = f"payload-{round_no}-{wid}-{seq}"
                            entry = LedgerEntry(row_id, worker_name, round_no, "regular", payload)
                            tracker.mark_in_flight(row_id)
                            with conn.cursor() as cur:
                                cur.execute(
                                    "INSERT INTO ct_ledger (row_id, worker, round_no, kind, payload) "
                                    "VALUES (%s, %s, %s, %s, %s)",
                                    (entry.row_id, entry.worker, entry.round_no, entry.kind, entry.payload),
                                )
                            conn.commit()
                            tracker.mark_committed(entry)
                            active_evt.set()
                except (psycopg.Error, OSError):
                    pass
                except Exception as exc:
                    worker_fatal.append(f"{worker_name}: {exc!r}")

            def savepoint_rollback_worker() -> None:
                seq = 0
                try:
                    with connect(autocommit=False) as conn:
                        while not stop_evt.is_set():
                            seq += 1
                            if seq % 2 == 1:
                                outer_id = f"r{round_no}-sp-keep-{seq}"
                                inner_id = f"r{round_no}-sp-drop-{seq}"
                                outer = LedgerEntry(outer_id, "sp", round_no, "savepoint_outer", f"keep-{seq}")
                                tracker.mark_in_flight(outer_id)
                                tracker.mark_must_not_exist(inner_id, "savepoint_rollback")
                                with conn.cursor() as cur:
                                    cur.execute(
                                        "INSERT INTO ct_ledger (row_id, worker, round_no, kind, payload) "
                                        "VALUES (%s, %s, %s, %s, %s)",
                                        (outer.row_id, outer.worker, outer.round_no, outer.kind, outer.payload),
                                    )
                                    cur.execute("SAVEPOINT sp_inner")
                                    cur.execute(
                                        "INSERT INTO ct_ledger (row_id, worker, round_no, kind, payload) "
                                        "VALUES (%s, %s, %s, %s, %s)",
                                        (inner_id, "sp", round_no, "savepoint_inner", f"drop-{seq}"),
                                    )
                                    cur.execute("ROLLBACK TO SAVEPOINT sp_inner")
                                    cur.execute("RELEASE SAVEPOINT sp_inner")
                                conn.commit()
                                tracker.mark_committed(outer)
                            else:
                                rb_id = f"r{round_no}-full-rb-{seq}"
                                tracker.mark_must_not_exist(rb_id, "full_rollback")
                                with conn.cursor() as cur:
                                    cur.execute(
                                        "INSERT INTO ct_ledger (row_id, worker, round_no, kind, payload) "
                                        "VALUES (%s, %s, %s, %s, %s)",
                                        (rb_id, "sp", round_no, "full_rollback", f"rb-{seq}"),
                                    )
                                conn.rollback()
                            active_evt.set()
                except (psycopg.Error, OSError):
                    pass
                except Exception as exc:
                    worker_fatal.append(f"savepoint: {exc!r}")

            def two_pc_worker() -> None:
                seq = 0
                try:
                    with connect(autocommit=True) as conn:
                        while not stop_evt.is_set():
                            seq += 1
                            gid = f"ct_gid_r{round_no}_{seq}"
                            row_id = f"r{round_no}-2pc-{seq}"
                            do_commit = (seq % 2 == 1)
                            if do_commit:
                                tracker.mark_in_flight(row_id)
                            else:
                                tracker.mark_must_not_exist(row_id, "2pc_rollback")
                            conn.execute("BEGIN")
                            conn.execute(
                                "INSERT INTO ct_ledger (row_id, worker, round_no, kind, payload) "
                                "VALUES (%s, %s, %s, %s, %s)",
                                (row_id, "2pc", round_no, "2pc_commit" if do_commit else "2pc_rollback", gid),
                            )
                            conn.execute(f"PREPARE TRANSACTION '{gid}'")
                            if do_commit:
                                conn.execute(f"COMMIT PREPARED '{gid}'")
                                tracker.mark_committed(
                                    LedgerEntry(row_id, "2pc", round_no, "2pc_commit", gid)
                                )
                            else:
                                conn.execute(f"ROLLBACK PREPARED '{gid}'")
                            active_evt.set()
                except (psycopg.Error, OSError):
                    pass
                except Exception as exc:
                    worker_fatal.append(f"2pc: {exc!r}")

            def vacuum_vector_worker() -> None:
                local_rng = random.Random(args.seed + round_no * 997)
                seq = 0
                try:
                    with connect(autocommit=True) as conn:
                        while not stop_evt.is_set():
                            seq += 1
                            vid = local_rng.randrange(DEFAULT_VECTOR_COUNT)
                            new_vec = [round(local_rng.uniform(-1.0, 1.0), 6) for _ in range(DEFAULT_VECTOR_DIM)]
                            conn.execute(
                                "UPDATE ct_vectors SET embedding = %s::vector WHERE id = %s",
                                (vec_literal(new_vec), vid),
                            )
                            tracker.record_vector_update()
                            if seq % 3 == 0:
                                conn.execute("VACUUM ct_ledger")
                                tracker.record_vacuum()
                            active_evt.set()
                except (psycopg.Error, OSError):
                    pass
                except Exception as exc:
                    worker_fatal.append(f"vacuum_vec: {exc!r}")

            threads = [
                *[threading.Thread(target=writer_worker, args=(i,), daemon=True) for i in range(args.writers)],
                threading.Thread(target=savepoint_rollback_worker, daemon=True),
                threading.Thread(target=two_pc_worker, daemon=True),
                threading.Thread(target=vacuum_vector_worker, daemon=True),
            ]
            for t in threads:
                t.start()

            active_evt.wait(timeout=5.0)
            flight_s = rng.uniform(args.min_flight_s, args.max_flight_s)
            # Ensure we actually hit commits + 2PC + rollbacks before crashing.
            wait_deadline = time.monotonic() + flight_s
            while time.monotonic() < wait_deadline:
                time.sleep(0.05)

            killed_pid = proc.pid
            sigkill_server(proc)
            stop_evt.set()
            for t in threads:
                t.join(timeout=5.0)

            round_errors: list[str] = list(worker_fatal)

            # 1. Run `pgarbor doctor` immediately after SIGKILL.
            doctor_rc, doctor_json = run_doctor(pgarbor_bin, db_path)
            if doctor_rc != 0 or not doctor_json.get("ok", False):
                round_errors.append(f"doctor failed after SIGKILL (rc={doctor_rc}): {doctor_json!r}")

            # 2. Check secondary branch isolation while DB is quiescent (no serve lock).
            sec_sentinel_rows = run_exec_json(
                pgarbor_bin,
                db_path,
                SECONDARY_BRANCH,
                "SELECT k, v FROM ct_branch_sentinel ORDER BY k",
            )
            sec_sentinels_got = [(str(r["k"]), str(r["v"])) for r in sec_sentinel_rows]
            sec_ledger_rows = run_exec_json(
                pgarbor_bin,
                db_path,
                SECONDARY_BRANCH,
                "SELECT count(*) AS c FROM ct_ledger",
            )
            sec_ledger_count = int(sec_ledger_rows[0]["c"]) if sec_ledger_rows else -1

            # 3. Restart server cleanly and verify ledger, main sentinels, and HNSW KNN.
            verify_proc, verify_restart_ms = start_server(pgarbor_bin, db_path, port, log_path)
            knn_note = ""
            knn_recall = 0.0
            in_doubt_2pc = 0
            try:
                with connect(autocommit=True) as conn:
                    with conn.cursor() as cur:
                        cur.execute("SELECT row_id, worker, round_no, kind, payload FROM ct_ledger")
                        actual_rows = [
                            (str(r[0]), str(r[1]), int(r[2]), str(r[3]), str(r[4]))
                            for r in cur.fetchall()
                        ]
                        committed_snap, must_not_exist_snap = tracker.snapshot_expected()
                        round_errors.extend(verify_ledger_rows(committed_snap, must_not_exist_snap, actual_rows))

                        cur.execute("SELECT k, v FROM ct_branch_sentinel ORDER BY k")
                        main_sentinels_got = [(str(r[0]), str(r[1])) for r in cur.fetchall()]
                        round_errors.extend(
                            verify_branch_isolation(
                                sec_sentinels_got,
                                expected_sec_sentinels,
                                sec_ledger_count,
                                main_sentinels_got,
                                main_sentinels,
                            )
                        )

                        # Verify pg_prepared_xacts count (informational; clean up after check).
                        cur.execute("SELECT gid FROM pg_prepared_xacts")
                        in_doubt_gids = [str(r[0]) for r in cur.fetchall()]
                        in_doubt_2pc = len(in_doubt_gids)
                        for gid in in_doubt_gids:
                            cur.execute(f"ROLLBACK PREPARED '{gid}'")

                        # Verify HNSW index exists and returns accurate KNN vs exact brute force.
                        cur.execute(
                            "SELECT count(*) FROM pg_indexes WHERE tablename = 'ct_vectors' "
                            "AND indexname = 'ct_vectors_hnsw'"
                        )
                        if cur.fetchone() != (1,):
                            round_errors.append("ct_vectors_hnsw index missing after crash recovery")
                        cur.execute("SELECT id, embedding::text FROM ct_vectors ORDER BY id")
                        all_vecs = {int(r[0]): parse_vec_literal(str(r[1])) for r in cur.fetchall()}
                        if len(all_vecs) != DEFAULT_VECTOR_COUNT:
                            round_errors.append(
                                f"ct_vectors row count mismatch: expected {DEFAULT_VECTOR_COUNT}, got {len(all_vecs)}"
                            )
                        query_vec = [round(rng.uniform(-1.0, 1.0), 6) for _ in range(DEFAULT_VECTOR_DIM)]
                        cur.execute("SET enable_seqscan = off")
                        cur.execute(
                            f"SELECT id, (embedding <-> %s::vector)::float8 AS dist "
                            f"FROM ct_vectors ORDER BY embedding <-> %s::vector LIMIT {DEFAULT_KNN_K}",
                            (vec_literal(query_vec), vec_literal(query_vec)),
                        )
                        hnsw_rows = [(int(r[0]), float(r[1])) for r in cur.fetchall()]
                        knn_ok, knn_recall, knn_note = verify_knn_accuracy(
                            hnsw_rows, all_vecs, query_vec, DEFAULT_KNN_K
                        )
                        if not knn_ok:
                            round_errors.append(knn_note)
            finally:
                stop_server_graceful(verify_proc)

            counts = tracker.snapshot_counts()
            r_report = {
                "round": round_no,
                "killed_pid": killed_pid,
                "flight_s": round(flight_s, 3),
                "restart_ms": round(restart_ms, 2),
                "verify_restart_ms": round(verify_restart_ms, 2),
                "doctor_exit_code": doctor_rc,
                "doctor_ok": bool(doctor_json.get("ok", False)),
                "round_new_committed": counts["committed_total"] - round_committed_before,
                "round_new_2pc_committed": counts["committed_2pc"] - round_2pc_before,
                "round_new_must_not_exist": counts["must_not_exist_total"] - round_rb_before,
                "in_doubt_2pc_rolled_back": in_doubt_2pc,
                "secondary_branch_ledger_rows": sec_ledger_count,
                "knn_recall": round(knn_recall, 4),
                "knn_note": knn_note,
                "ok": not round_errors,
                "errors": round_errors,
            }
            round_reports.append(r_report)
            global_errors.extend(f"round {round_no}: {e}" for e in round_errors)
            status_word = "PASS" if r_report["ok"] else "FAIL"
            print(
                f"Round {round_no}/{args.rounds} {status_word}: "
                f"pid={killed_pid} flight={r_report['flight_s']:.2f}s "
                f"new_committed={r_report['round_new_committed']} "
                f"(2pc={r_report['round_new_2pc_committed']}) "
                f"new_rb={r_report['round_new_must_not_exist']} "
                f"in_doubt_2pc={in_doubt_2pc} doctor_rc={doctor_rc} "
                f"sec_rows={sec_ledger_count} {knn_note}"
            )
            if round_errors:
                for e in round_errors:
                    print(f"  ERROR: {e}", file=sys.stderr)

        report = {
            "ok": not global_errors,
            "pgarbor_bin": str(pgarbor_bin),
            "rounds_requested": args.rounds,
            "rounds_completed": len(round_reports),
            "writers": args.writers,
            "seed": args.seed,
            "startup_ms": round(startup_ms, 2) if startup_ms is not None else None,
            "idle_rss_kb": idle_rss_kb,
            "totals": tracker.snapshot_counts(),
            "rounds": round_reports,
            "errors": global_errors,
        }
        print("\n" + format_summary(report))
        if args.json:
            args.json.parent.mkdir(parents=True, exist_ok=True)
            args.json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        return 0 if report["ok"] else 1
    finally:
        if created_tmp and not args.keep_dir:
            shutil.rmtree(work_dir, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    return run_live_torture(args)


if __name__ == "__main__":
    raise SystemExit(main())
